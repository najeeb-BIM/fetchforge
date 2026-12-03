//! Segment plan for multi-connection downloads (std only, no I/O).
//!
//! Ported in spirit from Zing's dynamic in-order connection splitting
//! (MIT, github.com/dxniyvl/Zing): every segment tracks two positions,
//! `reserved` (the next byte handed to its worker) and `committed` (every
//! byte before it is written to disk). A worker that runs out of work
//! "steals" half of the slowest segment that still has the most bytes
//! left, so one slow connection no longer holds the whole download.
//! `committed` is what the checkpoint stores, so a paused or crashed
//! download resumes every segment from bytes that really reached disk.
//!
//! Invariants (checked by the unit tests at the bottom):
//! * segments never overlap and together cover `0..total` exactly;
//! * `start <= committed <= reserved <= end + 1` for every segment;
//! * a steal only moves bytes that no worker has reserved yet, so a
//!   byte is written by exactly one worker.

/// Smallest piece a steal may create (each half gets at least this much).
pub const MIN_STEAL_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub start: u64,
    /// Inclusive end byte. May shrink when another worker steals the tail.
    pub end: u64,
    pub reserved: u64,
    pub committed: u64,
    pub owner: Option<usize>,
}

impl Segment {
    pub fn is_complete(&self) -> bool {
        self.committed > self.end
    }
    fn unreserved(&self) -> u64 {
        (self.end + 1).saturating_sub(self.reserved)
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub total: u64,
    pub segs: Vec<Segment>,
}

impl Plan {
    /// Split `0..total` into `n` near-equal segments (n is clamped to 1..=total).
    pub fn new(total: u64, n: usize) -> Plan {
        let n = (n.max(1) as u64).min(total.max(1));
        let chunk = total.div_ceil(n);
        let mut segs = Vec::new();
        let mut start = 0u64;
        while start < total {
            let end = (start + chunk - 1).min(total - 1);
            segs.push(Segment {
                start,
                end,
                reserved: start,
                committed: start,
                owner: None,
            });
            start = end + 1;
        }
        Plan { total, segs }
    }

    /// Rebuild a plan from a checkpoint of `(start, end, committed)` triples.
    /// Returns None unless the triples tile `0..total` exactly with valid
    /// committed positions, so a damaged checkpoint can never cause a gap
    /// or an overlap in the finished file.
    pub fn from_checkpoint(total: u64, triples: &[(u64, u64, u64)]) -> Option<Plan> {
        if total == 0 || triples.is_empty() {
            return None;
        }
        let mut sorted = triples.to_vec();
        sorted.sort_by_key(|t| t.0);
        let mut expect = 0u64;
        let mut segs = Vec::with_capacity(sorted.len());
        for (start, end, committed) in sorted {
            if start != expect || end < start || end >= total {
                return None;
            }
            if committed < start || committed > end + 1 {
                return None;
            }
            segs.push(Segment {
                start,
                end,
                reserved: committed,
                committed,
                owner: None,
            });
            expect = end + 1;
        }
        if expect != total {
            return None;
        }
        Some(Plan { total, segs })
    }

    pub fn checkpoint(&self) -> Vec<(u64, u64, u64)> {
        self.segs
            .iter()
            .map(|s| (s.start, s.end, s.committed))
            .collect()
    }

    pub fn done_bytes(&self) -> u64 {
        self.segs.iter().map(|s| s.committed - s.start).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.segs.iter().all(Segment::is_complete)
    }

    /// Give `worker` a segment to download: first an unowned unfinished
    /// one, otherwise the tail half of the segment with the most unreserved
    /// bytes (if that half is big enough to be worth a new connection).
    /// Returns the segment index, or None when there is nothing left to do.
    pub fn claim(&mut self, worker: usize) -> Option<usize> {
        if let Some(i) = self
            .segs
            .iter()
            .position(|s| s.owner.is_none() && !s.is_complete())
        {
            self.segs[i].owner = Some(worker);
            self.segs[i].reserved = self.segs[i].committed;
            return Some(i);
        }
        let (victim, remaining) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.owner.is_some() && !s.is_complete())
            .map(|(i, s)| (i, s.unreserved()))
            .max_by_key(|(_, r)| *r)?;
        if remaining < 2 * MIN_STEAL_BYTES {
            return None;
        }
        let v = &mut self.segs[victim];
        let mid = v.reserved + remaining / 2;
        let new_seg = Segment {
            start: mid,
            end: v.end,
            reserved: mid,
            committed: mid,
            owner: Some(worker),
        };
        v.end = mid - 1;
        self.segs.push(new_seg);
        Some(self.segs.len() - 1)
    }

    /// Reserve up to `n` bytes of segment `idx` for writing. Returns the
    /// file offset and how many bytes may be written there (0 when the
    /// segment is finished or its tail was stolen).
    pub fn reserve(&mut self, idx: usize, n: u64) -> (u64, u64) {
        let s = &mut self.segs[idx];
        let allowed = n.min(s.unreserved());
        let off = s.reserved;
        s.reserved += allowed;
        (off, allowed)
    }

    /// Mark bytes up to (not including) `upto` as written to disk.
    pub fn commit(&mut self, idx: usize, upto: u64) {
        let s = &mut self.segs[idx];
        if upto > s.committed && upto <= s.reserved {
            s.committed = upto;
        }
    }

    /// Forget reservations that were never written (before a retry).
    pub fn rewind(&mut self, idx: usize) {
        let s = &mut self.segs[idx];
        s.reserved = s.committed;
    }

    /// Give a segment back (its connection gave up): unwritten
    /// reservations are dropped and any worker may claim it again.
    pub fn release(&mut self, idx: usize) {
        let s = &mut self.segs[idx];
        s.reserved = s.committed;
        s.owner = None;
    }

    /// Release every unfinished segment (before a new round of workers).
    pub fn release_all(&mut self) {
        for i in 0..self.segs.len() {
            self.release(i);
        }
    }

    /// Current inclusive end of segment `idx` and its resume position.
    pub fn range(&self, idx: usize) -> (u64, u64) {
        let s = &self.segs[idx];
        (s.committed, s.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_tiles(p: &Plan) {
        let mut v: Vec<&Segment> = p.segs.iter().collect();
        v.sort_by_key(|s| s.start);
        let mut expect = 0;
        for s in v {
            assert_eq!(s.start, expect);
            assert!(s.start <= s.committed && s.committed <= s.reserved && s.reserved <= s.end + 1);
            expect = s.end + 1;
        }
        assert_eq!(expect, p.total);
    }

    #[test]
    fn new_plan_tiles_total() {
        for (total, n) in [(10u64, 3usize), (1, 8), (7_000_001, 32), (5, 5), (4, 9)] {
            let p = Plan::new(total, n);
            assert_tiles(&p);
            assert!(p.segs.len() <= n.max(1));
        }
    }

    #[test]
    fn reserve_commit_and_complete() {
        let mut p = Plan::new(100, 2);
        let a = p.claim(0).unwrap();
        let b = p.claim(1).unwrap();
        assert_ne!(a, b);
        let (off, n) = p.reserve(a, 80);
        assert_eq!((off, n), (0, 50));
        p.commit(a, off + n);
        let (off, n) = p.reserve(b, 70);
        assert_eq!((off, n), (50, 50));
        p.commit(b, off + n);
        assert!(p.is_complete());
        assert_eq!(p.done_bytes(), 100);
        assert_eq!(p.reserve(a, 10).1, 0);
        assert!(p.claim(2).is_none());
    }

    #[test]
    fn steal_splits_largest_unreserved_tail() {
        let total = 8 * MIN_STEAL_BYTES;
        let mut p = Plan::new(total, 1);
        let a = p.claim(0).unwrap();
        let (off, n) = p.reserve(a, MIN_STEAL_BYTES);
        p.commit(a, off + n);
        let b = p.claim(1).expect("should steal");
        assert_tiles(&p);
        let remaining = total - MIN_STEAL_BYTES;
        assert_eq!(p.segs[b].start, MIN_STEAL_BYTES + remaining / 2);
        assert_eq!(p.segs[a].end, p.segs[b].start - 1);
        // The victim can now only reserve up to its new end.
        let (_, n) = p.reserve(a, total);
        assert_eq!(n, remaining / 2);
    }

    #[test]
    fn no_steal_when_too_small() {
        let mut p = Plan::new(2 * MIN_STEAL_BYTES - 1, 1);
        p.claim(0).unwrap();
        assert!(p.claim(1).is_none());
    }

    #[test]
    fn checkpoint_roundtrip_and_rejects_damage() {
        let mut p = Plan::new(1000, 3);
        let a = p.claim(0).unwrap();
        let (o, n) = p.reserve(a, 100);
        p.commit(a, o + n);
        let cp = p.checkpoint();
        let q = Plan::from_checkpoint(1000, &cp).unwrap();
        assert_eq!(q.done_bytes(), 100);
        assert_tiles(&q);
        // Gap, overlap, wrong total, bad committed.
        assert!(Plan::from_checkpoint(1000, &[(0, 400, 0), (402, 999, 402)]).is_none());
        assert!(Plan::from_checkpoint(1000, &[(0, 500, 0), (400, 999, 400)]).is_none());
        assert!(Plan::from_checkpoint(999, &cp).is_none());
        assert!(Plan::from_checkpoint(1000, &[(0, 999, 1001)]).is_none());
        assert!(Plan::from_checkpoint(1000, &[]).is_none());
    }

    #[test]
    fn released_segment_is_claimed_again() {
        let mut p = Plan::new(100, 2);
        let a = p.claim(0).unwrap();
        let b = p.claim(1).unwrap();
        let (o, n) = p.reserve(a, 30);
        p.commit(a, o + 10);
        let _ = n;
        p.release(a);
        let (o, n) = p.reserve(b, 50);
        p.commit(b, o + n);
        assert_eq!(p.claim(1), Some(a));
        assert_eq!(p.range(a), (10, 49));
    }

    #[test]
    fn rewind_drops_unwritten_reservation() {
        let mut p = Plan::new(100, 1);
        let a = p.claim(0).unwrap();
        let (o, n) = p.reserve(a, 30);
        p.commit(a, o + 10);
        let _ = n;
        p.rewind(a);
        assert_eq!(p.range(a), (10, 99));
        assert_eq!(p.reserve(a, 5), (10, 5));
    }

    #[test]
    fn randomised_many_workers_never_double_write() {
        // Deterministic pseudo-random schedule of reserve/commit/claim.
        let total = 40 * MIN_STEAL_BYTES + 12345;
        let mut p = Plan::new(total, 4);
        let mut written = vec![0u8; total as usize];
        let mut cur: Vec<Option<usize>> = vec![None; 6];
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200_000 {
            if p.is_complete() {
                break;
            }
            let w = (rnd() % 6) as usize;
            if cur[w].is_none() {
                cur[w] = p.claim(w);
                continue;
            }
            let idx = cur[w].unwrap();
            let want = rnd() % (300 * 1024) + 1;
            let (off, n) = p.reserve(idx, want);
            if n == 0 {
                cur[w] = None;
                continue;
            }
            for b in &mut written[off as usize..(off + n) as usize] {
                *b += 1;
            }
            p.commit(idx, off + n);
            assert_tiles(&p);
        }
        assert!(p.is_complete());
        assert!(written.iter().all(|&b| b == 1));
    }
}
