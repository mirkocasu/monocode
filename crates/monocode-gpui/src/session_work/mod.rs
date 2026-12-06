//! What a session did to its checkout, as the conversation and the
//! transcript read it: the commit pill's actions and the evidence in tool rows
//! of files edited and commits made.
mod action;
mod evidence;

pub(crate) use action::GitAction;
pub(crate) use evidence::{WorkEvidence, WorkRead, report_of, runs};
