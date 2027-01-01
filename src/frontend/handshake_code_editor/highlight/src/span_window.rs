use crate::HighlightSpan;

/// Spans sorted by their start, with an index for the ones that reach into a byte range.
#[derive(Clone, Debug, Default)]
pub struct SpanWindow {
    spans: Vec<HighlightSpan>,
    prefix_max_end: Vec<usize>,
}

impl SpanWindow {
    pub(crate) fn from_spans(spans: Vec<HighlightSpan>) -> Self {
        let mut prefix_max_end = Vec::with_capacity(spans.len());
        let mut max_end = 0usize;
        for span in &spans {
            max_end = max_end.max(span.byte_range.end);
            prefix_max_end.push(max_end);
        }
        Self {
            spans,
            prefix_max_end,
        }
    }

    pub(crate) fn spans(&self) -> &[HighlightSpan] {
        &self.spans
    }

    /// The spans that overlap `start..end`.
    pub fn overlapping(&self, start: usize, end: usize) -> impl Iterator<Item = &HighlightSpan> {
        let bounds = if end <= start {
            0..0
        } else {
            let first = self
                .prefix_max_end
                .partition_point(|max_end| *max_end <= start);
            let last = self
                .spans
                .partition_point(|span| span.byte_range.start < end);
            first..last
        };
        self.spans[bounds]
            .iter()
            .filter(move |span| span.byte_range.end > start)
    }
}
