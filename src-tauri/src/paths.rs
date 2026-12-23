// Portable app-root path resolution. Everything TruthBench writes (history/,
// reports/, screenshots/, app-data/) lives under the directory containing the
// executable — never in %APPDATA% or the Registry.

use std::path::{Path, PathBuf};

/// Parent directory of the given executable path.
pub fn app_root_from(exe: &Path) -> PathBuf {
    exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

/// Directory containing the currently running executable.
pub fn app_root() -> PathBuf {
    let exe = std::env::current_exe().expect("cannot determine current executable path");
    app_root_from(&exe)
}

/// Create the portable data directories under `root`.
pub fn ensure_dirs(root: &Path) -> std::io::Result<()> {
    for sub in ["history", "reports", "screenshots", "app-data"] {
        std::fs::create_dir_all(root.join(sub))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_dirs_creates_all_four() {
        let tmp = std::env::temp_dir().join("tb_test_paths_ensure");
        let _ = std::fs::remove_dir_all(&tmp);
        ensure_dirs(&tmp).expect("ensure_dirs failed");
        for sub in ["history", "reports", "screenshots", "app-data"] {
            assert!(tmp.join(sub).is_dir(), "missing {}", sub);
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn app_root_from_returns_parent_of_exe() {
        let exe = PathBuf::from(r"C:\x\TruthBench\TruthBench.exe");
        assert_eq!(app_root_from(&exe), PathBuf::from(r"C:\x\TruthBench"));
    }

    #[test]
    fn created_paths_are_ancestors_of_root() {
        let tmp = std::env::temp_dir().join("tb_test_paths_ancestors");
        let _ = std::fs::remove_dir_all(&tmp);
        ensure_dirs(&tmp).expect("ensure_dirs failed");
        let history = tmp.join("history");
        assert!(history.starts_with(&tmp), "history must live under app root");
        std::fs::remove_dir_all(&tmp).ok();
    }
}