//! The commit pill's actions: what each one is called, what the transcript
//! shows for its turn and what the agent is told. A turn sent by an action is
//! recognised by the `action` its first row records, never by its text.
use monocode_core::transcript::Row;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GitAction {
    Stage,
    Commit,
    CommitPush,
    /// The follow-up to Commit, never offered in the menu.
    Push,
}

impl GitAction {
    pub(crate) const ALL: [Self; 3] = [Self::Stage, Self::Commit, Self::CommitPush];
    pub(crate) const EVERY: [Self; 4] = [Self::Stage, Self::Commit, Self::CommitPush, Self::Push];
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::Commit => "commit",
            Self::CommitPush => "commit-push",
            Self::Push => "push",
        }
    }
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Self::EVERY.into_iter().find(|action| action.id() == id)
    }
    /// The action that sent a message, as its row records it: what the row
    /// shows is whatever the user could also type.
    pub(crate) fn of_row(row: &Row) -> Option<Self> {
        row.action.as_deref().and_then(Self::from_id)
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Stage => "Stage",
            Self::Commit => "Commit",
            Self::CommitPush => "Commit & push",
            Self::Push => "Push",
        }
    }
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Stage => "Stage only this session's changes",
            Self::Commit => "Stage and commit with a written message",
            Self::CommitPush => "Commit, then push the branch",
            Self::Push => "Push this session's commits",
        }
    }
    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::Stage => "plus",
            Self::Commit => "git-commit",
            Self::CommitPush | Self::Push => "cloud-upload",
        }
    }
    /// What the transcript shows for the turn.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Stage => "Stage your changes",
            Self::Commit => "Commit your changes",
            Self::CommitPush => "Commit and push your changes",
            Self::Push => "Push your commits",
        }
    }
    /// What the agent receives instead.
    pub(crate) fn prompt(self) -> String {
        if self == Self::Push {
            return "Push the current branch with git.\n\nDo not stage, commit, amend or change anything else. Use `git push`, or `git push -u origin <branch>` when the branch has no upstream. Never force-push. If the push is rejected, stop and report it; do not pull, rebase or merge.\n\nFinish with a short reply saying where it was pushed.".into();
        }
        let task = match self {
            Self::Stage => "Stage the changes you made in this session with git. Do not commit.",
            Self::Commit => "Commit the changes you made in this session with git.",
            Self::CommitPush | Self::Push => {
                "Commit the changes you made in this session with git, then push the branch."
            }
        };
        let mut rules = vec![
            "Work out which files you created, edited, renamed or deleted in this session from this conversation, then check them against `git status` and `git diff`.",
            "Name every path explicitly. Never use `git add .`, `git add -A`, `git add -u`, `git commit -a` or any other repository-wide form.",
            "If a file also holds changes that are not yours, take only your own hunks when you can separate them reliably (for example with `git apply --cached`). Otherwise leave that file out and say why.",
            "Leave everything else as it is: do not unstage, stash, reset, check out, or discard any other change.",
        ];
        if self != Self::Stage {
            rules.extend([
                "Commit only your paths, listing them explicitly (`git commit -m \"…\" -- <paths>`), so anything someone else staged stays out of the commit. If you staged partial hunks, check that `git diff --cached` holds nothing but your changes and commit the index instead.",
                "Write the message from what you did and why: a short summary line, then a body only if the change needs explaining. Follow the style of `git log`.",
                "Do not amend, and do not skip hooks. If a hook fails because of your change, fix it and retry; otherwise stop and report the failure.",
            ]);
        }
        rules.push(match self {
            Self::Stage | Self::Commit => "Do not push.",
            Self::CommitPush | Self::Push => {
                "Then push the current branch (`git push`, or `git push -u origin <branch>` when it has no upstream). Never force-push. If the push is rejected, stop and report it; do not pull, rebase or merge."
            }
        });
        let report = match self {
            Self::Stage => "the output of `git diff --cached --stat`",
            Self::Commit => "the commit's short hash and summary line, and the files it includes",
            Self::CommitPush | Self::Push => {
                "the commit's short hash and summary line, the files it includes, and where it was pushed"
            }
        };
        format!(
            "{task}\n\nOther agents and the user may be working in this same checkout, so the working tree can hold changes that are not yours. Include only what you changed:\n\n{}\n\nIf you changed nothing in this session, say so and stop. Otherwise finish with a short reply listing {report}, plus any changes you deliberately left out.",
            rules
                .iter()
                .map(|rule| format!("- {rule}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }
}
