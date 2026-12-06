//! The actions the command table binds. They live here, apart from the views
//! that handle them, so the table depends on nothing that changes often.
use gpui::actions;

actions!(
    workspace,
    [
        NewCodex,
        NewClaude,
        NewInProject,
        OpenProject,
        CloseTab,
        CloseAllTabs,
        ArchiveSession,
        VisitBack,
        VisitForward,
        NextTab,
        PreviousTab,
        ToggleSidebar,
        FocusSearch,
        SearchFiles,
        FocusNext,
        FocusPrevious,
        CloseOtherTabs,
        PreviousSession,
        NextSession,
        PreviousSessionInTab,
        NextSessionInTab,
        PreviousProject,
        NextProject,
        MoveProjectBack,
        MoveProjectForward,
        SwitchModel,
        ChangeEffort,
        ToggleRightPanel,
        SplitRight,
        SplitDown,
        FocusPaneLeft,
        FocusPaneRight,
        FocusPaneUp,
        FocusPaneDown,
        ToggleTerminal,
        NewTerminal,
        SplitTerminal,
        ToggleLayout,
        ToggleWorkspaceStyle,
        OpenSettings,
        GoToFile,
        OpenCommandPalette,
        OpenInbox,
        OpenNotes,
        CheckForUpdates,
        MinimizeWindow,
        ZoomWindow,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        Reload,
        SidebarAppearance,
        About
    ]
);

/// `Tab: Activate 1–8` with the slot, or `Tab: Activate Last` with -1.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = workspace, no_json)]
pub(crate) struct ActivateTab(pub isize);

pub(crate) mod editor {
    gpui::actions!(file_editor, [Find, Replace]);
}

pub(crate) mod lightbox {
    gpui::actions!(image_lightbox, [ZoomIn, ZoomOut, ResetZoom]);
}
