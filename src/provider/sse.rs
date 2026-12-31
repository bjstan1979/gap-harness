//! Server-sent events of a model response.
use eventsource_stream::{EventStream, Eventsource};
use futures::{Stream, StreamExt};

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// `eventsource-stream` 0.2.3 panics on the byte order mark that the format
/// allows at the start of a stream (RUSTSEC-2026-0733, no fixed release).
pub(super) fn events<B, E>(
    stream: impl Stream<Item = Result<B, E>> + Unpin,
) -> EventStream<impl Stream<Item = Result<Vec<u8>, E>> + Unpin>
where
    B: AsRef<[u8]>,
{
    let mut head = Some(Vec::new());
    let stripped = stream.filter_map(move |chunk| {
        let chunk = chunk.map(|bytes| {
            let Some(start) = head.as_mut() else {
                return bytes.as_ref().to_vec();
            };
            start.extend_from_slice(bytes.as_ref());
            if start.len() < BOM.len() && BOM.starts_with(start) {
                return Vec::new(); // Still undecided.
            }
            let start = head.take().unwrap_or_default();
            start.strip_prefix(BOM).map(<[u8]>::to_vec).unwrap_or(start)
        });
        std::future::ready(match chunk {
            Ok(bytes) if bytes.is_empty() => None,
            other => Some(other),
        })
    });
    stripped.eventsource()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn data(chunks: &[&[u8]]) -> Vec<String> {
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
            chunks.iter().map(|c| Ok(c.to_vec())).collect();
        events(futures::stream::iter(chunks))
            .map(|event| event.unwrap().data)
            .collect()
            .await
    }

    #[tokio::test]
    async fn a_leading_byte_order_mark_is_dropped_wherever_it_is_split() {
        let body = b"\xEF\xBB\xBFdata: one\n\ndata: \xEF\xBB\xBFtwo\n\n";
        let expected = ["one", "\u{feff}two"];
        assert_eq!(data(&[body]).await, expected);
        for cut in 1..body.len() {
            assert_eq!(data(&[&body[..cut], &body[cut..]]).await, expected, "{cut}");
        }
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        assert_eq!(data(&bytes).await, expected);
        assert_eq!(data(&[b"data: x\n\n"]).await, ["x"]);
        assert!(data(&[b"\xEF\xBB"]).await.is_empty());
    }
}
