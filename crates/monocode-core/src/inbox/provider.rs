//! The five Inbox providers and everything the app says about each one by name.
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    GitHub,
    Linear,
    Jira,
    GitLab,
    AzureDevOps,
}

impl Provider {
    /// In the order the source bar and the connection dialogs list them.
    pub const ALL: [Provider; 5] = [
        Provider::GitHub,
        Provider::Linear,
        Provider::Jira,
        Provider::GitLab,
        Provider::AzureDevOps,
    ];

    /// The id stored in preferences, credential names and automation triggers.
    pub fn id(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Linear => "linear",
            Self::Jira => "jira",
            Self::GitLab => "gitlab",
            Self::AzureDevOps => "azuredevops",
        }
    }
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }
    /// The short name on the source bar and in notices.
    pub fn label(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Linear => "Linear",
            Self::Jira => "Jira",
            Self::GitLab => "GitLab",
            Self::AzureDevOps => "ADO",
        }
    }
    /// The name spelled out, where there is room for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::AzureDevOps => "Azure DevOps",
            other => other.label(),
        }
    }
    /// Issue trackers have no repositories or pull requests of their own.
    pub fn is_tracker(self) -> bool {
        matches!(self, Self::Linear | Self::Jira)
    }
    /// What this provider calls a reviewable change.
    pub fn change_request(self) -> &'static str {
        match self {
            Self::GitLab => "merge request",
            _ => "pull request",
        }
    }
    /// The name of its mark in the app's icon assets.
    pub fn mark(self) -> &'static str {
        match self {
            Self::GitHub => "inbox-github",
            Self::Linear => "inbox-linear",
            Self::Jira => "inbox-jira",
            Self::GitLab => "inbox-gitlab",
            Self::AzureDevOps => "inbox-azuredevops",
        }
    }
    /// Colour of the provider's mark when it has a brand colour of its own.
    pub fn brand_color(self) -> Option<u32> {
        match self {
            Self::Jira => Some(0x2684ff),
            Self::GitLab => Some(0xfc6d26),
            _ => None,
        }
    }
    /// A full-colour mark, for the places that show one instead of the
    /// tinted icon.
    pub fn color_artwork(self) -> Option<&'static str> {
        match self {
            Self::GitLab => Some("inbox-gitlab-color.svg"),
            _ => None,
        }
    }
    /// Whether "assigned to me" is a to-do list across repositories rather
    /// than a filter on the listed ones.
    pub fn lists_todos(self) -> bool {
        matches!(self, Self::GitLab | Self::AzureDevOps)
    }
    /// Sources whose list rows carry the author, so the author filter applies.
    pub fn has_authors(self) -> bool {
        self == Self::GitHub
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_match_the_stored_form() {
        for provider in Provider::ALL {
            assert_eq!(Provider::parse(provider.id()), Some(provider));
            assert_eq!(
                serde_json::to_string(&provider).unwrap(),
                format!("\"{}\"", provider.id()),
                "ViewState and the automation triggers store this id"
            );
        }
        assert_eq!(Provider::parse("bitbucket"), None);
    }

    #[test]
    fn naming_follows_the_provider() {
        assert_eq!(Provider::GitLab.change_request(), "merge request");
        assert_eq!(Provider::AzureDevOps.change_request(), "pull request");
        assert_eq!(Provider::AzureDevOps.label(), "ADO");
        assert_eq!(Provider::AzureDevOps.name(), "Azure DevOps");
        assert!(Provider::Jira.is_tracker() && !Provider::GitHub.is_tracker());
    }
}
