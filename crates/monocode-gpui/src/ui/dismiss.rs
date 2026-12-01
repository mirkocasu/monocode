//! The escape key's action, handled by whichever menu, picker or overlay is
//! open, so none of them has to import the shell that binds it.
use gpui::actions;

actions!(workspace, [DismissMenu]);
