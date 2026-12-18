//! Per-tab read-only subagent side panel state and transitions.

use loom_app_client::{ClientError, SessionEventParams, SessionHistoryResult};

use crate::transcript::{NoticeLevel, Transcript};

use super::effects::Effect;
use super::state::AppState;

/// Maximum number of history messages requested for a child session.
pub const SUBAGENT_HISTORY_LIMIT: u32 = 200;

/// Loading status of the side panel history and live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidePanelStatus {
    /// History request is in flight; live events are ignored.
    Loading,
    /// History loaded and live events are applied to the panel transcript.
    Ready,
    /// History request failed; live events are ignored.
    Error(String),
}

/// Read-only transcript view for one child session.
#[derive(Debug)]
pub struct SubagentSidePanel {
    /// Child session shown in the panel and targeted by live event routing.
    pub session_id: String,
    /// Current load/live status.
    pub status: SidePanelStatus,
    /// Self-contained read-only transcript with its own scroll state.
    pub transcript: Transcript,
}

impl SubagentSidePanel {
    /// Create a panel in the loading state with an empty transcript.
    pub fn loading(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            status: SidePanelStatus::Loading,
            transcript: Transcript::new(),
        }
    }

    /// Whether the panel is ready to apply live child events.
    pub fn is_ready(&self) -> bool {
        matches!(self.status, SidePanelStatus::Ready)
    }
}

impl AppState {
    /// Toggle the read-only subagent side panel for this tab.
    ///
    /// Closing never touches the parent subscription. Opening targets the most
    /// recent child session referenced by the transcript and requests its
    /// history; with no child reference it leaves a notice and stays closed.
    pub fn toggle_subagent_panel(&mut self) -> Vec<Effect> {
        if self.side_panel.is_some() {
            self.side_panel = None;
            return Vec::new();
        }
        let Some(session_id) = self.transcript.latest_subagent_session_id() else {
            self.transcript
                .push_notice("no subagent session in this transcript", NoticeLevel::Dim);
            return Vec::new();
        };
        self.side_panel = Some(SubagentSidePanel::loading(session_id.clone()));
        vec![Effect::LoadSubagentHistory { session_id }]
    }

    /// Close the side panel if one is open, leaving parent state untouched.
    pub fn close_side_panel(&mut self) -> bool {
        self.side_panel.take().is_some()
    }

    /// Apply one child-session event to the open, ready side panel.
    ///
    /// Events for another session, or while the panel is loading or failed,
    /// are ignored. This only mutates the panel transcript; parent cursor,
    /// active-turn, and transcript state are untouched.
    pub fn handle_side_panel_event(&mut self, params: &SessionEventParams) -> bool {
        let Some(panel) = self.side_panel.as_mut() else {
            return false;
        };
        if panel.session_id != params.session_id || !panel.is_ready() {
            return false;
        }
        panel.transcript.apply_event(&params.event)
    }

    /// Fill the side panel transcript from a `session/history` outcome.
    pub(crate) fn apply_subagent_history_outcome(
        &mut self,
        session_id: &str,
        result: Result<SessionHistoryResult, ClientError>,
    ) {
        let Some(panel) = self.side_panel.as_mut() else {
            return;
        };
        if panel.session_id != session_id || !matches!(&panel.status, SidePanelStatus::Loading) {
            return;
        }
        match result {
            Ok(page) if page.session_id == session_id => {
                panel.transcript = Transcript::from_snapshot_messages(&page.messages);
                panel.status = SidePanelStatus::Ready;
            }
            Ok(_) => {
                panel.status =
                    SidePanelStatus::Error("subagent history session mismatch".to_string());
            }
            Err(error) => {
                panel.status = SidePanelStatus::Error(error.to_string());
            }
        }
    }
}
