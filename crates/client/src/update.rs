//! Local executable path check for the window's Restart button.
use std::path::Path;

/// Whether `path` is an absolute path on a drive letter (`C:\…` or `\\?\C:\…`): never a share
/// (`\\server\…`, `\\?\UNC\…`), a device path (`\\.\…`) or a relative path. A path a helper
/// reports (for its exe) is only used then: whoever claims this computer's name must not make
/// the app read or start a file elsewhere.
pub fn is_local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_absolute_local_drive_paths_count() {
        let local = [
            r"C:\x\vilicus.exe",
            r"d:\dist\x64\vilicus.exe",
            r"\\?\C:\x\vilicus.exe",
        ];
        let not_local = [
            r"\\server\share\vilicus.exe",
            r"\\?\UNC\server\share\vilicus.exe",
            r"\\.\C:\x\vilicus.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\vilicus.exe",
            r"vilicus.exe",
            r"dist\x64\vilicus.exe",
            r"\x\vilicus.exe",
            r"C:vilicus.exe",
            "",
        ];
        for path in local {
            assert!(is_local_drive(Path::new(path)), "{path}");
        }
        for path in not_local {
            assert!(!is_local_drive(Path::new(path)), "{path}");
        }
    }
}
