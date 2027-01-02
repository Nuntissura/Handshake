use crate::HighlightSpan;

/// Spans in the order of the text and without overlap.
#[derive(Clone, Debug, Default)]
pub struct SpanWindow {
    spans: Vec<HighlightSpan>,
}

impl SpanWindow {
    pub(crate) fn from_spans(spans: Vec<HighlightSpan>) -> Self {
        Self { spans }
    }

    /// The spans that overlap `start..end`.
    pub fn overlapping(&self, start: usize, end: usize) -> impl Iterator<Item = &HighlightSpan> {
        let first = self
            .spans
            .partition_point(|span| span.byte_range.end <= start);
        let spans = self.spans[first..].iter();
        spans.take_while(move |span| span.byte_range.start < end.max(start))
    }
}
