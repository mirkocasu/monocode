//! A temporary folder for tests, removed when dropped so a failed assertion
//! leaves nothing behind.
use std::path::{Path, PathBuf};

pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(crate) fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "monocode-{label}-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::ScratchDir;

    #[test]
    fn the_folder_is_removed_even_when_a_test_panics() {
        let path = std::panic::catch_unwind(|| {
            let scratch = ScratchDir::new("scratch-check");
            std::fs::write(scratch.join("file"), "x").unwrap();
            std::panic::panic_any(scratch.to_path_buf());
        })
        .unwrap_err()
        .downcast::<std::path::PathBuf>()
        .unwrap();
        assert!(!path.exists());
    }
}
