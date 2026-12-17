use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(std::path::Path::parent)
        .ok_or("CARGO_MANIFEST_DIR has no grandparent")?;

    // `env!` (not std::env::var) so rustc records the dep and re-runs this
    // script when the workspace version bumps.
    println!("cargo:rerun-if-changed=../Cargo.toml");
    let version = env!("CARGO_PKG_VERSION");
    println!("cargo:rustc-env=JFN_APP_VERSION={version}");

    // VERSION_FULL = "<VERSION>+<git short hash>[-dirty]", but only for
    // pre-release VERSIONs (those with a "-suffix"); a clean release stays
    // bare. xtask injects JFN_GIT_HASH/JFN_GIT_DIRTY as the authoritative
    // source; fall back to gitoxide for a bare `cargo build`.
    println!("cargo:rerun-if-env-changed=JFN_GIT_HASH");
    println!("cargo:rerun-if-env-changed=JFN_GIT_DIRTY");
    println!("cargo:rerun-if-env-changed=CEF_RESOURCES_DIR");
    let (git_hash, dirty) = match std::env::var("JFN_GIT_HASH") {
        Ok(h) if !h.is_empty() => {
            let dirty = std::env::var("JFN_GIT_DIRTY").as_deref() == Ok("1");
            (h, dirty)
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => git_info(repo_root)?,
        Err(error) => return Err(error.into()),
    };
    let version_full = if !version.contains('-') || git_hash.is_empty() {
        version.to_string()
    } else if dirty {
        format!("{version}+{git_hash}-dirty")
    } else {
        format!("{version}+{git_hash}")
    };
    println!("cargo:rustc-env=JFN_APP_VERSION_FULL={version_full}");
    track_git_refs(repo_root)?;

    let web_dir = repo_root.join("src").join("web");
    for entry in std::fs::read_dir(&web_dir)? {
        let p = entry?.path();
        println!("cargo:rerun-if-changed={}", p.display());
    }
    Ok(())
}

/// Fallback for bare `cargo build` (no xtask). Empty hash when there is no repo.
fn git_info(repo_root: &std::path::Path) -> Result<(String, bool), Box<dyn std::error::Error>> {
    if !repo_root.join(".git").try_exists()? {
        return Ok((String::new(), false));
    }
    let repo = gix::discover(repo_root)?;
    let hash = repo.head_id()?.to_hex_with_len(7).to_string();
    Ok((hash, repo.is_dirty()?))
}

/// Re-run when HEAD moves. `git_dir` holds HEAD; `common_dir` holds refs/packed-refs
/// (they differ under a linked worktree).
fn track_git_refs(repo_root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    if !repo_root.join(".git").try_exists()? {
        return Ok(());
    }
    let repo = gix::discover(repo_root)?;
    println!(
        "cargo:rerun-if-changed={}",
        repo.git_dir().join("HEAD").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        repo.common_dir().join("packed-refs").display()
    );
    if let Some(r) = repo.head_ref()? {
        let name = r.name().as_bstr().to_string();
        println!(
            "cargo:rerun-if-changed={}",
            repo.common_dir().join(name).display()
        );
    }
    Ok(())
}
