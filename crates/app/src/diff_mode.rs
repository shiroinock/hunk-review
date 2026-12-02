use std::fs;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffMode {
    #[default]
    Unified,
    Split,
}

impl DiffMode {
    pub const OPTIONS: [Self; 2] = [Self::Unified, Self::Split];

    pub fn selected(self) -> usize {
        match self {
            Self::Unified => 0,
            Self::Split => 1,
        }
    }
}

pub fn load(path: &Path) -> DiffMode {
    match fs::read_to_string(path).as_deref().map(str::trim) {
        Ok("split") => DiffMode::Split,
        _ => DiffMode::Unified,
    }
}

pub fn save(path: &Path, mode: DiffMode) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let value = match mode {
        DiffMode::Unified => "unified",
        DiffMode::Split => "split",
    };
    // Each app process writes on its UI thread. Rename keeps readers in other windows
    // from seeing a partial preference.
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = fs::write(&temporary, value).and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    // The app has no tempfile dependency.
    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let path = std::env::temp_dir().join(format!(
                "hunk-review-{}-{}-{}",
                std::process::id(),
                time.as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn round_trip() {
        let dir = TempDir::new();
        let path = dir.0.join("state/diff-mode");
        for (mode, value) in [(DiffMode::Split, "split"), (DiffMode::Unified, "unified")] {
            save(&path, mode).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), value);
            assert_eq!(load(&path), mode);
        }
    }

    #[test]
    fn unknown_mode_uses_unified() {
        let dir = TempDir::new();
        let path = dir.0.join("diff-mode");
        fs::write(&path, "unknown").unwrap();
        assert_eq!(load(&path), DiffMode::Unified);
    }

    #[test]
    fn missing_file_uses_unified() {
        let dir = TempDir::new();
        assert_eq!(load(&dir.0.join("diff-mode")), DiffMode::Unified);
    }
}
