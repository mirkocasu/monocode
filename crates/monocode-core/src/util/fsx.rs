//! File writes that a crash or a concurrent reader never sees half done.
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// New contents for `target`, written to an owner-only temporary file beside
/// it and renamed over it on `commit`. Dropping it without committing removes
/// the temporary file.
pub struct Staged {
    temp: tempfile::NamedTempFile,
    target: PathBuf,
}

impl Staged {
    pub fn beside(target: &Path) -> io::Result<Self> {
        let dir = target
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let temp = tempfile::Builder::new()
            .prefix(&format!(".{name}."))
            .suffix(".tmp")
            .tempfile_in(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            temp,
            target: target.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        self.temp.path()
    }

    pub fn file(&mut self) -> &mut File {
        self.temp.as_file_mut()
    }

    /// Flush the new contents to disk, then replace the target with them.
    pub fn commit(self) -> io::Result<()> {
        self.temp.as_file().sync_all()?;
        self.temp
            .persist(&self.target)
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        if let Some(dir) = self.target.parent() {
            let _ = File::open(dir).and_then(|dir| dir.sync_all());
        }
        Ok(())
    }
}

/// Replace `path` with `bytes`, readable only by the owner, even when the file
/// it replaces was readable by others.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut staged = Staged::beside(path)?;
    staged.file().write_all(bytes)?;
    staged.commit()
}

/// An owner-only file in the temp folder holding `contents`, under a name
/// other users cannot guess. It is deleted when the returned path is dropped.
pub fn private_temp(name: &str, contents: &[u8]) -> io::Result<tempfile::TempPath> {
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{stem}-"))
        .suffix(&format!(".{extension}"))
        .tempfile()?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    Ok(file.into_temp_path())
}

/// Replace `dest` with a copy of `source`, keeping the source's permissions.
pub fn copy_atomic(source: &Path, dest: &Path) -> io::Result<()> {
    let mut staged = Staged::beside(dest)?;
    io::copy(&mut File::open(source)?, staged.file())?;
    std::fs::set_permissions(staged.path(), std::fs::metadata(source)?.permissions())?;
    staged.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn a_private_write_tightens_a_file_that_others_could_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(entries(dir.path()), ["token"]);
    }

    #[test]
    fn an_uncommitted_write_leaves_the_old_file_and_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "old").unwrap();
        let mut staged = Staged::beside(&path).unwrap();
        staged.file().write_all(b"half").unwrap();
        drop(staged);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(entries(dir.path()), ["config.json"]);
    }

    #[test]
    fn a_failed_rename_removes_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("taken");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inside"), "x").unwrap();
        assert!(write_private(&target, b"new").is_err());
        assert_eq!(entries(dir.path()), ["taken"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_temporary_body_file_is_private_and_removed_after_use() {
        use std::os::unix::fs::PermissionsExt;
        let temp = private_temp("monocode-pr.md", b"body").unwrap();
        let path = temp.to_path_buf();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "body");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(path.extension().is_some_and(|ext| ext == "md"));
        drop(temp);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_keeps_the_source_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("auth.json");
        std::fs::write(&source, "secret").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640)).unwrap();
        let dest = dir.path().join("copy.json");
        copy_atomic(&source, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "secret");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}
