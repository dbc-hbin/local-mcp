use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Output {
    history: HeadTail<{ 256 * 1024 }>,
    unread: HeadTail<{ 1024 * 1024 }>,
    completion_collected: bool,
}

pub(super) struct Chunk {
    pub(super) text: String,
    pub(super) omitted: usize,
    pub(super) replayed: bool,
}

impl Output {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        self.history.push(bytes);
        self.unread.push(bytes);
    }

    pub(super) fn snapshot(&self) -> Chunk {
        self.history.render(self.completion_collected, true).0
    }

    pub(super) fn preview(&self) -> Chunk {
        let mut preview = HeadTail::<8192>::default();
        preview.push(&self.history.head);
        let (a, b) = self.history.tail.as_slices();
        preview.push(a);
        preview.push(b);
        preview.omitted += self.history.omitted;
        preview.render(true, true).0
    }

    pub(super) fn collect(&mut self, finished: bool) -> Chunk {
        if finished && self.completion_collected {
            return self.snapshot();
        }
        // A running drain never consumes the first completion, even at EOF.
        let (chunk, pending) = self.unread.render(finished, false);
        self.unread = HeadTail::default();
        self.unread.push(&pending);
        self.completion_collected = finished;
        chunk
    }
}

#[derive(Default)]
struct HeadTail<const LIMIT: usize> {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

impl<const LIMIT: usize> HeadTail<LIMIT> {
    fn push(&mut self, bytes: &[u8]) {
        let half = LIMIT / 2;
        let (head, tail) = bytes.split_at(bytes.len().min(half - self.head.len()));
        self.head.extend_from_slice(head);
        let excess = (self.tail.len() + tail.len()).saturating_sub(half);
        self.omitted += excess;
        let evict = excess.min(self.tail.len());
        self.tail.drain(..evict);
        self.tail.extend(&tail[excess - evict..]);
    }

    fn render(&self, finished: bool, replayed: bool) -> (Chunk, Vec<u8>) {
        let mut bytes = Vec::with_capacity(self.head.len() + self.tail.len());
        let mut omitted = self.omitted;
        if omitted == 0 {
            // A scalar can straddle the midpoint while the two halves are adjacent.
            bytes.extend_from_slice(&self.head);
            bytes.extend(&self.tail);
        } else {
            let cut = incomplete_suffix(&self.head);
            let skip = self
                .tail
                .iter()
                .take(3)
                .take_while(|&&b| is_continuation(b))
                .count();
            omitted += cut + skip;
            bytes.extend_from_slice(&self.head[..self.head.len() - cut]);
            bytes.extend_from_slice(format!("\n... {omitted} bytes omitted ...\n").as_bytes());
            bytes.extend(self.tail.iter().skip(skip));
        }
        let pending = if finished {
            Vec::new()
        } else {
            bytes.split_off(bytes.len() - incomplete_suffix(&bytes))
        };
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        (
            Chunk {
                text,
                omitted,
                replayed,
            },
            pending,
        )
    }
}

fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

// Only a potentially valid UTF-8 prefix needs another read, never malformed bytes.
fn incomplete_suffix(bytes: &[u8]) -> usize {
    let end = &bytes[bytes.len().saturating_sub(3)..];
    if let Some(start) = end.iter().rposition(|&b| !is_continuation(b))
        && let Err(error) = std::str::from_utf8(&end[start..])
        && error.error_len().is_none()
    {
        return end.len() - start;
    }
    0
}
