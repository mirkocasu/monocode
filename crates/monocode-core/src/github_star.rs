//! Whether the active GitHub CLI account has starred MonoCode, and starring it.
use std::path::PathBuf;

pub const REPOSITORY_URL: &str = "https://github.com/hardbeat920/monocode";
const STAR_ENDPOINT: &str = "/user/starred/hardbeat920/monocode";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StarStatus {
    Starred,
    NotStarred,
    /// `gh` is missing, signed out or offline; the prompt stays out of the way.
    Unavailable,
}

pub fn status_blocking() -> StarStatus {
    status_from_result(gh(&["api", "--silent", STAR_ENDPOINT]))
}

pub fn star_blocking() -> Result<(), String> {
    gh(&["api", "--silent", "--method", "PUT", STAR_ENDPOINT]).map(|_| ())
}

fn gh(args: &[&str]) -> Result<String, String> {
    crate::util::gh::gh(&root())?.args(args).run()
}

fn root() -> PathBuf {
    crate::util::env::home().unwrap_or_else(std::env::temp_dir)
}

fn status_from_result(result: Result<String, String>) -> StarStatus {
    match result {
        Ok(_) => StarStatus::Starred,
        Err(error) if error.contains("HTTP 404") => StarStatus::NotStarred,
        Err(_) => StarStatus::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_a_missing_star_from_an_unavailable_check() {
        assert_eq!(status_from_result(Ok(String::new())), StarStatus::Starred);
        assert_eq!(
            status_from_result(Err("gh: Not Found (HTTP 404)".into())),
            StarStatus::NotStarred
        );
        assert_eq!(
            status_from_result(Err("GitHub CLI is not installed".into())),
            StarStatus::Unavailable
        );
    }
}
