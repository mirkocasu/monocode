//! A folder holding a fake Codex app-server for the runtime tests. The fake is
//! a python3 script, because it has to speak the provider's wire protocol.
use std::{os::unix::fs::PermissionsExt, path::PathBuf};

pub(super) struct Fixture(pub PathBuf);
impl Fixture {
    pub(super) fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "monocode-runtime-{label}-{}",
            monocode_core::util::ids::new_id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// Writes `script` as the provider executable and returns its path.
    pub(super) fn mock_provider(&self, script: &str) -> PathBuf {
        let python = std::process::Command::new("python3")
            .arg("--version")
            .output();
        assert!(
            python.is_ok_and(|output| output.status.success()),
            "these tests run a python3 script as the provider; install python3"
        );
        let binary = self.0.join("mock-provider");
        std::fs::write(&binary, format!("#!/usr/bin/env python3\n{script}")).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
