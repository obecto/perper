//! Lets the Rust tests link against the Python interpreter.
//!
//! The Python build sets `extension-module` and links against nothing. Tests
//! embed an interpreter, so they need its shared library. Many systems install
//! only the versioned file, for example `libpython3.14.so.1.0`, while the
//! linker looks for `libpython3.14.so`, which belongs to a development package.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_EXTENSION_MODULE").is_some() {
        return Ok(());
    }
    pyo3_build_config::add_libpython_rpath_link_args();
    let config = pyo3_build_config::get();
    if let (true, Some(name), Some(directory)) =
        (config.shared(), config.lib_name(), config.lib_dir())
    {
        let file = format!("lib{name}.so");
        let directory = Path::new(directory);
        if cfg!(target_os = "linux")
            && !directory.join(&file).exists()
            && let Some(versioned) = versioned_library(directory, &file)?
        {
            let out = PathBuf::from(env::var("OUT_DIR")?);
            let link = out.join(&file);
            if link.is_symlink() {
                fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(versioned, &link)?;
            println!("cargo:rustc-link-search=native={}", out.display());
        }
    }
    Ok(())
}

/// The installed `libpython3.x.so.<version>`.
fn versioned_library(directory: &Path, file: &str) -> io::Result<Option<PathBuf>> {
    let prefix = format!("{file}.");
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}
