//! Host-only observations. Neither a path nor a manifest is authorization to move files.
use super::{checked_path, directory, identity, redirected};
use ora_utils::path::PhysicalDirectory;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    directory: bool,
    length: u64,
    modified: SystemTime,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Preview {
    // Pin the original object across confirmation, including on filesystems that reuse IDs.
    original: PhysicalDirectory,
    entries: BTreeMap<PathBuf, Entry>,
    pub(super) files: usize,
    pub(super) bytes: u64,
}

/// Require a complete inventory. Storage estimates may skip links, a recycle preview cannot.
pub(super) fn preview(root: &Path, relative: &str, expected: &str) -> io::Result<Preview> {
    let path = checked_path(root, relative)?;
    let result = inventory(&path, expected, 50_000)?;
    if identity(&checked_path(root, relative)?)? != expected {
        return Err(io::Error::other("managed path changed"));
    }
    Ok(result)
}

/// Bound both enumeration and the memory consumed by deep relative names.
fn inventory(path: &Path, expected: &str, limit: usize) -> io::Result<Preview> {
    let reject = || io::Error::other("unverified managed chat contents");
    if identity(path)? != expected {
        return Err(reject());
    }
    let original = PhysicalDirectory::open(path)?;
    let mut entries = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    let mut names = 16 * 1024 * 1024usize;
    let mut files = 0;
    let mut bytes = 0u64;
    while let Some(relative) = pending.pop() {
        let current = path.join(&relative);
        directory(&current)?;
        for child in fs::read_dir(current)? {
            let child = child?;
            let name = relative.join(child.file_name());
            names = names
                .checked_sub(name.as_os_str().len())
                .ok_or_else(reject)?;
            let metadata = fs::symlink_metadata(child.path())?;
            if entries.len() >= limit || redirected(&metadata) {
                return Err(reject());
            }
            if metadata.is_dir() {
                pending.push(name.clone());
            } else if metadata.is_file() {
                files += 1;
                bytes = bytes.checked_add(metadata.len()).ok_or_else(reject)?;
            } else {
                return Err(reject());
            }
            let entry = Entry {
                directory: metadata.is_dir(),
                length: metadata.len(),
                modified: metadata.modified()?,
            };
            if entries.insert(name, entry).is_some() {
                return Err(reject());
            }
        }
    }
    if files == 0 || identity(path)? != expected || PhysicalDirectory::open(path)? != original {
        return Err(reject());
    }
    Ok(Preview {
        original,
        entries,
        files,
        bytes,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Interrupted {
    Retained,
    NeedsVerification,
}

/// Only pending intents reach this check. A missing path cannot prove a successful move.
pub(super) fn reconcile(root: &Path, relative: &str, expected: &str) -> Interrupted {
    if checked_path(root, relative)
        .and_then(|p| identity(&p))
        .is_ok_and(|actual| actual == expected)
    {
        Interrupted::Retained
    } else {
        Interrupted::NeedsVerification
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_requires_all_entries_and_detects_manual_changes() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (relative, id) = super::super::allocate(tmp.path())?;
        let work = &tmp.path().join(&relative);
        fs::create_dir(work.join("sub"))?;
        assert!(preview(tmp.path(), &relative, &id).is_err());
        fs::write(work.join("sub/manual"), "keep")?;
        assert!(inventory(work, &id, 1).is_err());
        let before = preview(tmp.path(), &relative, &id)?;
        assert_eq!((before.files, before.bytes), (1, 4));
        assert_eq!(before, preview(tmp.path(), &relative, &id)?);
        fs::rename(work.join("sub/manual"), work.join("sub/other"))?;
        assert_ne!(before, preview(tmp.path(), &relative, &id)?);
        let renamed = preview(tmp.path(), &relative, &id)?;
        fs::write(work.join("sub/other"), "longer")?;
        assert_ne!(renamed, preview(tmp.path(), &relative, &id)?);
        Ok(())
    }

    #[test]
    fn links_and_non_managed_paths_are_ineligible() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (relative, id) = super::super::allocate(tmp.path())?;
        let work = tmp.path().join(&relative);
        fs::write(work.join("manual"), "keep")?;
        let target = tmp.path().join("outside");
        fs::create_dir(&target)?;
        fs::write(target.join("other"), "outside")?;
        assert!(preview(tmp.path(), &format!("./{relative}"), &id).is_err());
        assert_eq!(
            reconcile(tmp.path(), "../work", &id),
            Interrupted::NeedsVerification
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, work.join("link"))?;
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .current_dir(&work)
                .args(["/D", "/C", "mklink", "/J", "link", r"..\..\outside"])
                .output()?
                .status
                .success()
        );
        assert!(preview(tmp.path(), &relative, &id).is_err());
        assert_eq!(fs::read(target.join("other"))?, b"outside");
        Ok(())
    }

    #[test]
    fn interruption_never_moves_or_adopts_a_replacement() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (relative, id) = super::super::allocate(tmp.path())?;
        let work = tmp.path().join(&relative);
        fs::write(work.join("file"), "original")?;
        let _pinned = preview(tmp.path(), &relative, &id)?;
        assert_eq!(reconcile(tmp.path(), &relative, &id), Interrupted::Retained);
        fs::rename(&work, tmp.path().join("old"))?;
        assert_eq!(
            reconcile(tmp.path(), &relative, &id),
            Interrupted::NeedsVerification
        );
        fs::create_dir(&work)?;
        fs::write(work.join("file"), "new")?;
        assert!(preview(tmp.path(), &relative, &id).is_err());
        assert_eq!(
            reconcile(tmp.path(), &relative, &id),
            Interrupted::NeedsVerification
        );
        assert_eq!(fs::read(work.join("file"))?, b"new");
        assert_eq!(fs::read(tmp.path().join("old/file"))?, b"original");
        Ok(())
    }
}
