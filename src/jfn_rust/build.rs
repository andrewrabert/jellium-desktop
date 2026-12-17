//! Build-script hooks for the jellium-desktop binary.
//!
//! * On Windows, embed `resources/win/iconres.rc` so File Explorer
//!   surfaces the version, company, and product strings (FILE/PRODUCT
//!   version), and so the application icon shows up next to the .exe.
//!   The rc is processed by `embed-resource`, which shells out to the
//!   VS/MSVC `rc.exe` (or mingw's `windres` under non-MSVC toolchains).
//!
//! * On Windows we also hide the console: `[lib] crate-type = ["rlib"]`
//!   plus `[[bin]]` defaults to console subsystem; pass the
//!   `/SUBSYSTEM:WINDOWS` link arg so the binary launches without a
//!   spawned console window.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    decode_shell_logo()?;

    // Linux: bundle libcef.so / libmpv.so / libEGL.so etc. into a single
    // install dir alongside the binary (AppImage / flatpak / manual
    // install all follow this layout). $ORIGIN matches that and avoids
    // requiring LD_LIBRARY_PATH at runtime.
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
        // Permit later DT_NEEDED libraries (libcef.so) to resolve symbols
        // they don't list explicitly.
        println!("cargo:rustc-link-arg-bins=-Wl,--disable-new-dtags");
        // ELF symbol preemption needs our `wl_display_connect` interposer in the
        // dynamic symbol table to shadow libwayland's for libmpv.
        println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic");

        // Additional rpath entries for system / out-of-tree library
        // installs (e.g. Arch's `cef` package puts libcef.so in
        // /usr/lib/cef, jellium-desktop-libmpv-git in
        // /opt/jellium-desktop/libmpv/lib). xtask sets this when
        // --system-cef or --external-mpv resolves outside $ORIGIN.
        // Colon-separated; $ORIGIN entries still take precedence.
        println!("cargo:rerun-if-env-changed=JFN_EXTRA_RPATH");
        match std::env::var("JFN_EXTRA_RPATH") {
            Ok(extra) => {
                for entry in extra.split(':').filter(|s| !s.is_empty()) {
                    println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{entry}");
                }
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(error) => return Err(error.into()),
        }
    }

    #[cfg(target_os = "windows")]
    {
        // VS_VERSION_INFO is parameterized by VERSION + git-describe —
        // expand iconres.rc.in inline (the template uses @VAR@
        // placeholders, plain textual substitution).
        use std::path::PathBuf;

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or("CARGO_MANIFEST_DIR has no grandparent")?;
        let rc_template = repo_root
            .join("resources")
            .join("win")
            .join("iconres.rc.in");
        println!("cargo:rerun-if-changed={}", rc_template.display());

        let template = std::fs::read_to_string(&rc_template)?;

        // `env!` (not std::env::var) so rustc re-runs this script on a bump.
        println!("cargo:rerun-if-changed=../Cargo.toml");
        let version = env!("CARGO_PKG_VERSION").to_string();
        let mut major: u32 = env!("CARGO_PKG_VERSION_MAJOR").parse()?;
        let mut minor: u32 = env!("CARGO_PKG_VERSION_MINOR").parse()?;
        let mut patch: u32 = env!("CARGO_PKG_VERSION_PATCH").parse()?;
        let fileflags = if version.contains('-') {
            // Zero out FILEVERSION for dev builds so they can never be
            // confused with or outrank a release on numeric comparison.
            major = 0;
            minor = 0;
            patch = 0;
            "VS_FF_PRERELEASE"
        } else {
            "0x0L"
        };
        // "<VERSION>+<short hash>[-dirty]" for pre-release VERSIONs; a clean
        // release stays bare. xtask injects JFN_GIT_HASH/JFN_GIT_DIRTY; fall
        // back to gitoxide for bare `cargo build`.
        println!("cargo:rerun-if-env-changed=JFN_GIT_HASH");
        println!("cargo:rerun-if-env-changed=JFN_GIT_DIRTY");
        let (git_hash, dirty) = match std::env::var("JFN_GIT_HASH") {
            Ok(h) if !h.is_empty() => {
                let dirty = std::env::var("JFN_GIT_DIRTY").as_deref() == Ok("1");
                (h, dirty)
            }
            Ok(_) | Err(std::env::VarError::NotPresent) => git_info(repo_root)?,
            Err(error) => return Err(error.into()),
        };
        let version_full = if !version.contains('-') || git_hash.is_empty() {
            version.clone()
        } else if dirty {
            format!("{version}+{git_hash}-dirty")
        } else {
            format!("{version}+{git_hash}")
        };
        track_git_refs(repo_root)?;

        let cmake_source_dir = repo_root.to_string_lossy().replace('\\', "/");
        let expanded = template
            .replace("@APP_VERSION_MAJOR@", &major.to_string())
            .replace("@APP_VERSION_MINOR@", &minor.to_string())
            .replace("@APP_VERSION_PATCH@", &patch.to_string())
            .replace("@APP_VERSION_FILEFLAGS@", fileflags)
            .replace("@APP_VERSION_FULL@", &version_full)
            .replace("@CMAKE_SOURCE_DIR@", &cmake_source_dir);

        let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
        let rc_out = out_dir.join("iconres.rc");
        std::fs::write(&rc_out, expanded)?;

        embed_resource::compile(&rc_out, embed_resource::NONE).manifest_required()?;

        // Hide the console window for GUI launches. `/SUBSYSTEM:WINDOWS`
        // pairs with a `main`-style entrypoint via mainCRTStartup.
        println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:WINDOWS");
        println!("cargo:rustc-link-arg-bins=/ENTRY:mainCRTStartup");
    }

    Ok(())
}

/// Fallback for bare `cargo build` (no xtask). Empty hash when there is no repo.
#[cfg(target_os = "windows")]
fn git_info(repo_root: &std::path::Path) -> Result<(String, bool), Box<dyn std::error::Error>> {
    if !repo_root.join(".git").try_exists()? {
        return Ok((String::new(), false));
    }
    let repo = gix::discover(repo_root)?;
    let hash = repo.head_id()?.to_hex_with_len(7).to_string();
    Ok((hash, repo.is_dirty()?))
}

/// Re-run when HEAD moves. git_dir holds HEAD; common_dir holds refs/packed-refs
/// (they differ under a linked worktree).
#[cfg(target_os = "windows")]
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

// Decode once at build time so the shell uploads pixels without a runtime codec.
fn decode_shell_logo() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufReader, Write};

    let asset = concat!(env!("CARGO_MANIFEST_DIR"), "/src/shell/assets/logo.png");
    println!("cargo:rerun-if-changed={asset}");

    let decoder = png::Decoder::new(BufReader::new(std::fs::File::open(asset)?));
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err(format!(
            "{asset}: expected 8-bit RGBA, found {:?} at {:?}",
            info.color_type, info.bit_depth
        )
        .into());
    }
    let (width, height) = (info.width, info.height);

    let mut pixels = vec![
        0u8;
        reader
            .output_buffer_size()
            .ok_or("logo is too large to decode")?
    ];
    let frame = reader.next_frame(&mut pixels)?;
    pixels.truncate(frame.buffer_size());

    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out.join("logo.rgba"), &pixels)?;
    let mut dimensions = std::fs::File::create(out.join("logo_dimensions.rs"))?;
    writeln!(dimensions, "const WIDTH: u32 = {width};")?;
    writeln!(dimensions, "const HEIGHT: u32 = {height};")?;
    Ok(())
}
