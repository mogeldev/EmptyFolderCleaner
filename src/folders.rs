//! Filesystem logic: scanning and deleting empty folders.

use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use windows_sys::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
    SHFILEOPSTRUCTW,
};

const REPARSE_POINT: u32 = 0x400;

/// All folders below `root` that contain no file, children before parents.
/// `root` itself is never included. std handles paths beyond MAX_PATH.
pub fn scan(root: &Path, cancel: &AtomicBool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    scan_dir(root, cancel, &mut found);
    if found.last().is_some_and(|p| p == root) {
        found.pop();
    }
    found
}

fn scan_dir(dir: &Path, cancel: &AtomicBool, found: &mut Vec<PathBuf>) -> bool {
    // Unreadable counts as "not empty", to be safe.
    let Ok(entries) = fs::read_dir(dir) else { return false };
    let mut empty = true;
    for entry in entries {
        if cancel.load(Relaxed) {
            return false;
        }
        let Ok((path, meta)) = entry.and_then(|e| Ok((e.path(), e.metadata()?))) else {
            empty = false;
            continue;
        };
        // Links and junctions are not followed and never count as empty.
        if !meta.is_dir()
            || meta.file_attributes() & REPARSE_POINT != 0
            || !scan_dir(&path, cancel, found)
        {
            empty = false;
        }
    }
    if empty {
        found.push(dir.to_path_buf());
    }
    empty
}

/// Returns the drive root or system folder that `root` is, contains or lies in.
pub fn protected_dir(root: &Path) -> Option<PathBuf> {
    if root.parent().is_none() {
        return Some(root.to_path_buf());
    }
    let key = |p: &Path| format!("{}\\", p.to_string_lossy().trim_end_matches('\\')).to_uppercase();
    let root = key(root);
    [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
        "APPDATA",
        "LOCALAPPDATA",
    ]
    .iter()
    .filter_map(std::env::var_os)
    .filter(|v| !v.is_empty())
    .map(PathBuf::from)
    .find(|dir| {
        let dir = key(dir);
        root.starts_with(&dir) || dir.starts_with(&root)
    })
}

#[derive(Default)]
pub struct Report {
    pub deleted: usize,
    pub skipped: usize,
    pub gone: usize,
    pub errors: Vec<String>,
}

/// Deletes in the given order (deepest first, as produced by `scan`).
/// Each folder is checked again right before it is removed.
pub fn delete(paths: &[PathBuf], recycle: bool, cancel: &AtomicBool, done: &AtomicUsize) -> Report {
    let mut report = Report::default();
    for (i, path) in paths.iter().enumerate() {
        done.store(i, Relaxed);
        if cancel.load(Relaxed) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            report.gone += 1;
            continue;
        };
        let still_empty = meta.is_dir()
            && meta.file_attributes() & REPARSE_POINT == 0
            && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
        if !still_empty {
            report.skipped += 1;
            continue;
        }
        let result = if recycle { to_recycle_bin(path) } else { permanently(path) };
        match result {
            Ok(()) => report.deleted += 1,
            Err(reason) => report.errors.push(format!("{}  –  {reason}", path.display())),
        }
    }
    report
}

/// On drives without a Recycle Bin Windows deletes permanently without asking;
/// for empty folders nothing is lost.
fn to_recycle_bin(path: &Path) -> Result<(), String> {
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    // SHFileOperationW supports neither \\?\ nor long paths.
    if from.len() >= 260 {
        return Err("Path too long for the Recycle Bin".into());
    }
    // It expects a double-NUL-terminated list.
    from.extend([0, 0]);
    // SAFETY: all-zero is a valid SHFILEOPSTRUCTW; `from` outlives the call.
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        // These codes are Win16 leftovers, not Win32 error codes.
        Err(match code {
            0x71..=0x88 | 0xB7 | 0x402 | 0x10000 | 0x10074 => format!("Shell error ${code:x}"),
            _ => std::io::Error::from_raw_os_error(code).to_string(),
        })
    } else if op.fAnyOperationsAborted != 0 {
        Err("Operation aborted".into())
    } else {
        Ok(())
    }
}

/// Clears a read-only attribute if needed, and restores it if removal still fails.
fn permanently(path: &Path) -> Result<(), String> {
    let Err(mut error) = fs::remove_dir(path) else { return Ok(()) };
    if let Ok(meta) = fs::metadata(path) {
        let original = meta.permissions();
        let mut writable = original.clone();
        #[allow(clippy::permissions_set_readonly_false)] // Windows only
        writable.set_readonly(false);
        if original.readonly() && fs::set_permissions(path, writable).is_ok() {
            match fs::remove_dir(path) {
                Ok(()) => return Ok(()),
                Err(e) => error = e,
            }
            let _ = fs::set_permissions(path, original);
        }
    }
    Err(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("efc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_and_delete() {
        let root = temp("scan");
        let long = format!("{}\\{}", "x".repeat(150), "y".repeat(150));
        for d in ["a\\b\\c", "kept\\empty", "ümlaut ☃", "target", "linked", long.as_str()] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("kept\\file.txt"), "x").unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([root.join("linked\\j"), root.join("target")])
            .output()
            .unwrap();
        assert!(junction.status.success());

        let cancel = AtomicBool::new(false);
        let found = scan(&root, &cancel);
        let rel: Vec<_> = found.iter().map(|p| p.strip_prefix(&root).unwrap().to_owned()).collect();
        for d in ["a\\b\\c", "a\\b", "a", "kept\\empty", "ümlaut ☃", "target", long.as_str()] {
            assert!(rel.contains(&d.into()), "missing {d}");
        }
        assert_eq!(rel.len(), 8); // the above plus the long path's parent

        let mut readonly = fs::metadata(root.join("a")).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(root.join("a"), readonly).unwrap();
        fs::write(root.join("target\\new.txt"), "x").unwrap();

        let report = delete(&found, false, &cancel, &AtomicUsize::new(0));
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!((report.deleted, report.skipped, report.gone), (7, 1, 0));
        assert!(!root.join("a").exists() && root.join("target\\new.txt").exists());
        assert_eq!(delete(&found[..1], false, &cancel, &AtomicUsize::new(0)).gone, 1);

        fs::remove_dir(root.join("linked\\j")).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn system_areas_are_protected() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert!(protected_dir(Path::new("C:\\")).is_some());
        assert!(protected_dir(Path::new("\\\\server\\share")).is_some());
        assert!(protected_dir(&windows.join("System32")).is_some());
        assert!(protected_dir(Path::new("D:\\Data\\Photos")).is_none());
    }

    /// Leaves one empty folder in the real Recycle Bin: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn recycle_bin() {
        let root = temp("recycle");
        let dir = root.join("empty");
        fs::create_dir(&dir).unwrap();
        to_recycle_bin(&dir).unwrap();
        assert!(!dir.exists());
        fs::remove_dir(root).unwrap();
    }
}
