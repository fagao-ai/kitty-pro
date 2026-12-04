use nsh_updater::Download;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn package_path(directory: &Path, sha256: &str, suffix: &str) -> Option<PathBuf> {
    if sha256.len() != 64
        || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(suffix, "apk" | "msi")
    {
        return None;
    }
    Some(directory.join(format!(
        "kitty-pro-update-{}.{suffix}",
        sha256.to_ascii_lowercase()
    )))
}

pub(super) fn verified(path: &Path, sha256: &str, size: Option<u64>) -> bool {
    let Ok(metadata) = path.symlink_metadata() else {
        return false;
    };
    if !metadata.is_file()
        || size.is_some_and(|expected| metadata.len() != expected)
        || metadata.len() > super::MAX_UPDATE_ARCHIVE_BYTES
    {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut download = Download::new(sha256, size);
    let mut buffer = [0; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return download.finish().is_ok(),
            Ok(count) => {
                if download.update(&buffer[..count]).is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
}

pub(super) fn prune(directory: &Path, keep: Option<&Path>, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if keep == Some(path.as_path())
            || !name.starts_with("kitty-pro-update-")
            || !matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("apk" | "msi" | "part")
            )
        {
            continue;
        }
        let Ok(metadata) = path.symlink_metadata() else {
            continue;
        };
        if metadata.is_file()
            && metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= RETENTION)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn package_names_are_safe_and_content_addressed() {
        let hash = format!("{:x}", Sha256::digest(b"installer"));
        let directory = Path::new("updates");
        assert_eq!(
            package_path(directory, &hash, "apk"),
            package_path(directory, &hash.to_ascii_uppercase(), "apk")
        );
        assert!(package_path(directory, "../../escape", "apk").is_none());
        assert!(package_path(directory, &hash, "../exe").is_none());
    }

    #[test]
    fn cached_packages_are_rechecked_and_only_expired_owned_files_are_removed() {
        let directory =
            std::env::temp_dir().join(format!("kitty-installer-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"installer"));
        let current = package_path(&directory, &hash, "apk").unwrap();
        let old = directory.join("kitty-pro-update-legacy.apk");
        let partial = directory.join("kitty-pro-update-interrupted.part");
        let unrelated = directory.join("profile.json");
        let folder = directory.join("kitty-pro-update-directory.apk");
        for path in [&current, &old, &partial, &unrelated] {
            std::fs::write(path, b"installer").unwrap();
        }
        std::fs::create_dir_all(&folder).unwrap();
        assert!(verified(&current, &hash, Some(9)));
        assert!(!verified(&current, &hash, Some(10)));
        std::fs::write(&current, b"corrupted").unwrap();
        assert!(!verified(&current, &hash, Some(9)));
        prune(&directory, Some(&current), SystemTime::now());
        assert!(old.is_file());
        prune(
            &directory,
            Some(&current),
            SystemTime::now() + RETENTION + Duration::from_secs(1),
        );
        assert!(current.is_file());
        assert!(!old.exists());
        assert!(!partial.exists());
        assert!(unrelated.is_file());
        assert!(folder.is_dir());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
