//! Session marker path helpers shared by the chat-progress hook and turns
//! mirror. Legacy vendor transcript tailing was removed with the Pi-only fork.

use std::path::{Path, PathBuf};

/// Path of a session's `active-session-id` marker:
/// `<project>/.patelebot/chat/<sid>/active-session-id`.
pub fn active_session_id_path(project_dir: &Path, sid: &str) -> PathBuf {
    super::turns_mirror::chat_dir(project_dir, sid).join("active-session-id")
}
