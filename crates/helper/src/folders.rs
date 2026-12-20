//! Read one page of subdirectories on this helper's filesystem.

use std::{collections::BTreeSet, fs, path::Path};
use vilicus_protocol::{FolderEntry, FolderListing};

const PAGE_SIZE: usize = 128;

fn locations() -> Vec<FolderEntry> {
    let mut folders = Vec::new();
    if let Some(home) = std::env::home_dir().filter(|p| p.is_absolute())
        && let Ok(path) = home.into_os_string().into_string()
    {
        folders.push(FolderEntry {
            name: "Home".into(),
            path,
        });
    }
    #[cfg(windows)]
    {
        // GetLogicalDrives takes no pointers and returns one bit per drive letter.
        let drives = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        for letter in b'A'..=b'Z' {
            if drives & (1 << (letter - b'A')) != 0 {
                let path = format!("{}:\\", char::from(letter));
                folders.push(FolderEntry {
                    name: path.clone(),
                    path,
                });
            }
        }
    }
    #[cfg(not(windows))]
    folders.push(FolderEntry {
        name: "/".into(),
        path: "/".into(),
    });
    folders
}

pub(crate) fn list(path: Option<String>, after: Option<&str>) -> Result<FolderListing, String> {
    let Some(path) = path else {
        return Ok(FolderListing {
            path: None,
            parent: None,
            folders: locations(),
            has_more: false,
        });
    };
    let dir = Path::new(&path);
    if !dir.is_absolute() {
        return Err("Choose a folder with an absolute path".into());
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("Could not open this folder: {e}"))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Could not read this folder: {e}"))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if after.is_some_and(|last| name.as_str() <= last) {
            continue;
        }
        let kind = entry
            .file_type()
            .map_err(|e| format!("Could not read a folder entry: {e}"))?;
        if kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()) {
            names.insert(name);
            if names.len() > PAGE_SIZE + 1 {
                names.pop_last();
            }
        }
    }
    let has_more = names.len() > PAGE_SIZE;
    let folders = names
        .into_iter()
        .take(PAGE_SIZE)
        .map(|name| FolderEntry {
            path: dir.join(&name).to_string_lossy().into_owned(),
            name,
        })
        .collect();
    let parent = dir.parent().and_then(Path::to_str).map(str::to_owned);
    Ok(FolderListing {
        path: Some(path),
        parent,
        folders,
        has_more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_directories_in_sorted_pages_and_returns_the_host_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap();
        fs::write(tmp.path().join("file"), b"").unwrap();
        for n in 0..=PAGE_SIZE {
            fs::create_dir(tmp.path().join(format!("folder {n:03}"))).unwrap();
        }
        let first = list(Some(path.into()), None).unwrap();
        assert_eq!(first.folders.len(), PAGE_SIZE);
        assert!(first.has_more);
        assert_eq!(first.folders[0].name, "folder 000");
        let last = list(Some(path.into()), Some(&first.folders.last().unwrap().name)).unwrap();
        assert_eq!(last.folders.len(), 1);
        assert!(!last.has_more);
        let empty = list(Some(last.folders[0].path.clone()), None).unwrap();
        assert_eq!(empty.parent.as_deref(), Some(path));
        assert!(empty.folders.is_empty());
        assert!(list(Some("relative".into()), None).is_err());
        assert!(list(Some(tmp.path().join("file").to_str().unwrap().into()), None).is_err());
        assert!(!list(None, None).unwrap().folders.is_empty());
    }
}
