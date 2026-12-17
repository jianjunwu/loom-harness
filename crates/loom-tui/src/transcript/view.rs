//! Viewport rows exposed by the transcript with identity and finalization data.

use ratatui::text::Line;

use super::CellId;

/// One visible transcript row with its source cell and finalization state.
///
/// Blank separator rows between cells carry `cell_id: None` and are finalized
/// only when both neighboring cells are finalized, keeping the finalized rows
/// a conservative prefix that an inline renderer can commit safely.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptRow {
    /// Styled line for this viewport row.
    pub line: Line<'static>,
    /// Owning cell id, or `None` for a separator row.
    pub cell_id: Option<CellId>,
    /// Row index within the owning cell's cached lines.
    pub line_index: Option<usize>,
    /// Row index from the start of the full transcript document.
    pub document_row: usize,
    /// Whether this row belongs only to finalized content.
    pub finalized: bool,
}

impl TranscriptRow {
    /// Whether this row is the blank separator between two cells.
    pub fn is_separator(&self) -> bool {
        self.cell_id.is_none()
    }

    /// Whether this row is finalized and safe to commit.
    pub fn is_finalized(&self) -> bool {
        self.finalized
    }
}
