//! Bypass the copy-span planner when uploads are already disjoint.

use super::{CopySpan, copy_spans};

pub(super) struct Upload {
    pub(super) to: usize,
    pub(super) from: usize,
    pub(super) at: u64,
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) class: usize,
}

pub(super) enum Plan {
    Direct(usize),
    Spans(Vec<CopySpan>),
}

/// The destination bytes of the copies in one open list: (buffer, from, to),
/// sorted, with ranges that touch joined.
#[derive(Default)]
pub(super) struct Written(Vec<(usize, u64, u64)>);

impl Written {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// Whether one of `n` uploads writes a byte written already.
    pub(super) fn meets(&self, n: usize, upload: impl Fn(usize) -> Upload) -> bool {
        !self.0.is_empty()
            && (0..n).map(upload).any(|c| {
                // The first range that ends past the upload's start.
                let next = self.0.partition_point(|&(to, _, end)| (to, end) <= (c.to, c.at));
                c.len != 0
                    && self.0.get(next).is_some_and(|&(to, from, _)| to == c.to && from < c.at.saturating_add(c.len))
            })
    }

    pub(super) fn add(&mut self, n: usize, upload: impl Fn(usize) -> Upload) {
        // Most drains append in destination order. Join touching writes as
        // they arrive so a long contiguous run occupies just one slot.
        let mut ranges = (0..n).map(upload).filter(|c| c.len != 0).map(|c| (c.to, c.at, c.at.saturating_add(c.len)));
        while let Some(range) = ranges.next() {
            if let Some(last) = self.0.last_mut() {
                if (range.0, range.1) < (last.0, last.1) {
                    // A write can bridge several earlier ranges. Normalize
                    // the entire union, including the already joined prefix.
                    self.0.push(range);
                    self.0.extend(ranges);
                    return self.normalize();
                }
                if range.0 == last.0 && range.1 <= last.2 {
                    last.2 = last.2.max(range.2);
                    continue;
                }
            }
            self.0.push(range);
        }
    }

    fn normalize(&mut self) {
        self.0.sort_unstable();
        self.0.dedup_by(|next, last| {
            let joined = next.0 == last.0 && next.1 <= last.2;
            if joined {
                last.2 = last.2.max(next.2);
            }
            joined
        });
    }
}

/// The common case is grouped by destination, with increasing offsets.
fn linear(n: usize, upload: &impl Fn(usize) -> Upload) -> bool {
    let mut previous = None;
    for index in 0..n {
        let c = upload(index);
        let Some(end) = c.at.checked_add(c.len) else { return false };
        if c.len == 0 || previous.is_some_and(|(to, end)| c.to < to || (c.to == to && c.at < end)) {
            return false;
        }
        previous = Some((c.to, end));
    }
    true
}

/// Also accept interleaved uploads when each destination is ordered on its
/// own. Keep the number of comparisons per upload bounded.
fn interleaved(n: usize, upload: &impl Fn(usize) -> Upload) -> bool {
    let mut ends = [(0usize, 0u64); 8];
    let mut used = 0;
    for index in 0..n {
        let c = upload(index);
        let Some(end) = c.at.checked_add(c.len) else { return false };
        if c.len == 0 {
            return false;
        }
        if let Some((_, last)) = ends[..used].iter_mut().find(|(to, _)| *to == c.to) {
            if c.at < *last {
                return false;
            }
            *last = end;
        } else {
            if used == ends.len() {
                return false;
            }
            ends[used] = (c.to, end);
            used += 1;
        }
    }
    true
}

pub(super) fn prepare(n: usize, upload: impl Fn(usize) -> Upload) -> Plan {
    if linear(n, &upload) || (n >= 16 && interleaved(n, &upload)) {
        Plan::Direct(n)
    } else {
        Plan::Spans(copy_spans((0..n).map(|i| {
            let c = upload(i);
            (c.to, c.at, c.len)
        })))
    }
}

impl Plan {
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Direct(n) => *n == 0,
            Self::Spans(spans) => spans.is_empty(),
        }
    }

    /// Emit (upload index, destination offset, source offset, length).
    pub(super) fn emit(
        &self,
        upload: impl Fn(usize) -> Upload,
        copy: impl FnMut(usize, u64, u64, u64),
    ) {
        match self {
            Self::Direct(n) => emit(
                (0..*n).map(|i| (i, upload(i))),
                copy,
            ),
            Self::Spans(spans) => emit(
                spans.iter().map(|span| {
                    let mut c = upload(span.copy);
                    c.offset += span.from - c.at;
                    c.at = span.from;
                    c.len = span.to - span.from;
                    (span.copy, c)
                }),
                copy,
            ),
        }
    }
}

fn emit(
    mut uploads: impl Iterator<Item = (usize, Upload)>,
    mut copy: impl FnMut(usize, u64, u64, u64),
) {
    let Some((mut first, mut current)) = uploads.next() else { return };
    for (index, next) in uploads {
        if (current.to, current.from, current.class) == (next.to, next.from, next.class)
            && current.at.checked_add(current.len) == Some(next.at)
            && current.offset.checked_add(current.len) == Some(next.offset)
            && let Some(length) = current.len.checked_add(next.len)
        {
            current.len = length;
        } else {
            copy(first, current.at, current.offset, current.len);
            first = index;
            current = next;
        }
    }
    copy(first, current.at, current.offset, current.len);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_joins_runs_and_handles_a_late_bridge_across_drains() {
        let mut written = Written::default();
        let up = |to, at, len| Upload { to, at, len, from: 1, offset: 0, class: 0 };
        written.add(256, |i| up(1, i as u64 * 4, 4));
        assert_eq!(written.0, [(1, 0, 1024)]);
        assert!(!written.meets(1, |_| up(1, 1024, 1)));
        let next = [(1, 1028, 2), (1, 1030, 3), (1, 1023, 6), (0, 0, 2), (2, 7, 0), (1, 3, 4)];
        written.add(next.len(), |i| {
            let (to, at, len) = next[i];
            up(to, at, len)
        });
        assert_eq!(written.0, [(0, 0, 2), (1, 0, 1033)]);
        assert!(written.meets(1, |_| up(1, 1025, 1)));
        assert!(!written.meets(1, |_| up(2, 1025, 1)));
        written.clear();
        assert!(!written.meets(1, |_| up(0, 0, 2)));
    }

    #[test]
    fn direct_uploads_fold_only_matching_adjacent_ranges() {
        let info = |index| Upload {
            to: 0,
            from: 1,
            at: (index * 4) as u64,
            offset: (index * 4) as u64,
            len: 4,
            class: usize::from(index == 2),
        };
        let plan = prepare(3, info);
        assert!(matches!(plan, Plan::Direct(3)));
        let mut sent = Vec::new();
        plan.emit(info, |index, at, offset, len| sent.push((index, at, offset, len)));
        assert_eq!(sent, [(0, 0, 0, 8), (2, 8, 8, 4)]);
    }

    #[test]
    fn interleaved_uploads_need_disjoint_preordered_destinations() {
        let info = |index: usize| Upload {
            to: index % 2,
            from: 2,
            at: (index / 2 * 4) as u64,
            offset: (index * 4) as u64,
            len: 4,
            class: 0,
        };
        assert!(matches!(prepare(16, info), Plan::Direct(16)));
        let overlapping = |index| {
            let mut c = info(index);
            if index == 14 {
                c.at -= 2;
            }
            c
        };
        let plan = prepare(16, overlapping);
        assert!(matches!(plan, Plan::Spans(_)));
        let mut sent = Vec::new();
        plan.emit(overlapping, |index, at, offset, len| {
            if index == 12 || index == 14 {
                sent.push((index, at, offset, len));
            }
        });
        assert_eq!(sent, [(12, 24, 48, 2), (14, 26, 56, 4)]);
    }
}
