//! Message View header triage mapping shared by the renderer and surface focus.

use mail_core::domain::{StandardFolder, ThreadTriageAction};

use crate::app::mailbox_list::RowTriageControl;

/// Maps a row triage control to the action the Message View header performs.
pub(in crate::app) fn header_triage_action(
    control: RowTriageControl,
    folder: StandardFolder,
    is_unread: bool,
    is_starred: bool,
) -> ThreadTriageAction {
    match control {
        RowTriageControl::ToggleRead => ThreadTriageAction::SetRead(is_unread),
        RowTriageControl::ToggleStar => ThreadTriageAction::SetStarred(!is_starred),
        RowTriageControl::Archive => ThreadTriageAction::ArchiveThreadInboxOnly,
        RowTriageControl::MarkNotJunk => ThreadTriageAction::MarkNotJunk,
        RowTriageControl::Delete => {
            if folder == StandardFolder::Trash {
                ThreadTriageAction::ExpungeFromTrash
            } else {
                ThreadTriageAction::MoveToTrash
            }
        }
    }
}
