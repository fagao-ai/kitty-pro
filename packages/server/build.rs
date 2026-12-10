//! Embeds the packaged NSH web site when the release build names one.
//!
//! `nsh package --target web` writes content-hashed files, and this script turns
//! that directory into a Rust table of `include_bytes!` calls. The release job
//! packages the page first, then builds this crate with `KITTY_WEB_EMBED_DIR`
//! pointing at it, so the shipped server is one file with no `public/` beside it.
//!
//! Without the variable the table is empty and the binary falls back to a site
//! directory, which is what keeps ordinary `cargo build` and `cargo test` from
//! depending on a packaged page that only the release job creates.

use std::{
    env, fs,
    path::{Component, Path, PathBuf},
    process,
};

struct Embedded {
    url_path: String,
    source_path: PathBuf,
}

fn main() {
    println!("cargo:rerun-if-env-changed=KITTY_WEB_EMBED_DIR");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let destination = out_dir.join("embedded_site.rs");

    let Some(site) = env::var_os("KITTY_WEB_EMBED_DIR").filter(|value| !value.is_empty()) else {
        fs::write(&destination, "pub static FILES: &[EmbeddedFile] = &[];\n")
            .expect("write the empty embedded site table");
        return;
    };

    let site = PathBuf::from(site);
    let site = fs::canonicalize(&site).unwrap_or_else(|error| {
        fail(format!(
            "KITTY_WEB_EMBED_DIR={} cannot be read: {error}",
            site.display()
        ))
    });
    if !site.is_dir() {
        fail(format!(
            "KITTY_WEB_EMBED_DIR={} is not a directory",
            site.display()
        ));
    }
    println!("cargo:rerun-if-changed={}", site.display());

    let mut files = Vec::new();
    collect(&site, &site, &mut files).unwrap_or_else(|error| fail(error));
    files.sort_by(|left, right| left.url_path.cmp(&right.url_path));
    if !files.iter().any(|file| file.url_path == "index.html") {
        fail(format!(
            "the site at {} has no index.html at its root",
            site.display()
        ));
    }

    let mut generated = String::from("pub static FILES: &[EmbeddedFile] = &[\n");
    for file in files {
        println!("cargo:rerun-if-changed={}", file.source_path.display());
        let source = file.source_path.to_str().unwrap_or_else(|| {
            fail(format!(
                "refusing to embed {}; the build path is not UTF-8",
                file.source_path.display()
            ))
        });
        generated.push_str(&format!(
            "    EmbeddedFile {{ path: {:?}, bytes: include_bytes!({:?}) }},\n",
            file.url_path, source
        ));
    }
    generated.push_str("];\n");
    fs::write(&destination, generated).expect("write the embedded site table");
}

fn collect(root: &Path, directory: &Path, files: &mut Vec<Embedded>) -> Result<(), String> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        if name == ".DS_Store" {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        if file_type.is_symlink() {
            return Err(format!(
                "refusing to embed the symlink {}; package a plain site tree",
                path.display()
            ));
        }
        if file_type.is_dir() {
            collect(root, &path, files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(format!(
                "refusing to embed {}; it is not a regular file",
                path.display()
            ));
        }

        let relative = path
            .strip_prefix(root)
            .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?;
        let mut parts = Vec::new();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(format!(
                    "refusing to embed {}; its name is not a plain relative path",
                    path.display()
                ));
            };
            let part = part.to_str().ok_or_else(|| {
                format!(
                    "refusing to embed {}; a URL path must be UTF-8",
                    path.display()
                )
            })?;
            parts.push(part);
        }
        files.push(Embedded {
            url_path: parts.join("/"),
            source_path: fs::canonicalize(&path)
                .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?,
        });
    }
    Ok(())
}

fn fail(message: String) -> ! {
    eprintln!("error: {message}");
    process::exit(1);
}
