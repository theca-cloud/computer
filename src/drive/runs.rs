//! A download handed to Windows as it arrives, at any offset: chunks start and
//! end anywhere, Windows' transfers take 4 KiB-aligned runs (the file's end
//! excepted). What a transfer refuses is held and offered again: Windows
//! refuses one whose program closed the file, until another request comes.
//! Each run is handed over from an aligned address: from another, Windows
//! fails the write and the request with it.

use std::collections::BTreeMap;
use std::io;

const BLOCK: u64 = 4096;

/// The most held before the download gives up: nothing takes it (the file was
/// deleted while downloading).
const HELD: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct Runs {
    /// The file's size.
    size: u64,
    /// Handed over, in bytes.
    handed: u64,
    /// Arrived, not handed over, by offset; no two of them touch.
    parts: BTreeMap<u64, Vec<u8>>,
}

impl Runs {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            handed: 0,
            parts: BTreeMap::new(),
        }
    }

    pub fn handed(&self) -> u64 {
        self.handed
    }

    /// A chunk arrived: the whole runs it makes, of `run` bytes at most (a
    /// multiple of 4 KiB), are offered to `send` (data, offset), which says
    /// whether it took them.
    pub fn arrived(
        &mut self,
        offset: u64,
        data: &[u8],
        run: usize,
        send: impl FnMut(&[u8], u64) -> bool,
    ) -> io::Result<()> {
        let mut start = offset;
        let mut part = data.to_vec();
        if let Some((&before, held)) = self.parts.range(..offset).next_back()
            && before + held.len() as u64 == offset
        {
            start = before;
            let mut joined = self.parts.remove(&before).unwrap_or_default();
            joined.append(&mut part);
            part = joined;
        }
        if let Some(mut after) = self.parts.remove(&(offset + data.len() as u64)) {
            part.append(&mut after);
        }
        self.parts.insert(start, part);
        self.offer(run, send);
        if self.parts.values().map(Vec::len).sum::<usize>() > HELD {
            return Err(io::Error::other("Windows takes nothing of the download"));
        }
        Ok(())
    }

    /// What is held and makes whole runs, offered to `send` until it refuses.
    pub fn offer(&mut self, run: usize, mut send: impl FnMut(&[u8], u64) -> bool) {
        for start in self.parts.keys().copied().collect::<Vec<_>>() {
            let Some(mut part) = self.parts.remove(&start) else {
                continue;
            };
            let end = start + part.len() as u64;
            let from = start.next_multiple_of(BLOCK);
            let to = if end == self.size {
                end
            } else {
                end / BLOCK * BLOCK
            };
            let mut at = from;
            // Where the runs are copied to, to start on a block in memory.
            let mut copy = vec![0; run + BLOCK as usize];
            let skip = copy.as_ptr().align_offset(BLOCK as usize);
            while at < to {
                let n = (to - at).min(run as u64);
                let piece = (at - start) as usize..(at - start + n) as usize;
                let aligned = &mut copy[skip..skip + n as usize];
                aligned.copy_from_slice(&part[piece]);
                if !send(aligned, at) {
                    break;
                }
                at += n;
            }
            if at == from {
                self.parts.insert(start, part);
                continue;
            }
            self.handed += at - from;
            // What is left: before the first whole block, and after the last
            // one taken.
            let rest = part.split_off((at - start) as usize);
            part.truncate((from - start) as usize);
            if !part.is_empty() {
                self.parts.insert(start, part);
            }
            if !rest.is_empty() {
                self.parts.insert(at, rest);
            }
        }
    }

    /// Every chunk arrived: an error if not all of the file was taken.
    pub fn finished(&mut self, run: usize, send: impl FnMut(&[u8], u64) -> bool) -> io::Result<()> {
        self.offer(run, send);
        if self.handed != self.size {
            return Err(io::Error::other(
                "not all of the file was handed to Windows",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// Takes a run: aligned, but at the file's end, and the file's bytes.
    fn take(file: &[u8], got: &mut [bool], data: &[u8], offset: u64) {
        let at = offset as usize;
        assert_eq!(at % 4096, 0, "aligned start");
        assert_eq!(data.as_ptr() as usize % 4096, 0, "aligned memory");
        assert!(
            data.len().is_multiple_of(4096) || at + data.len() == file.len(),
            "aligned length at {at}"
        );
        assert_eq!(data, &file[at..at + data.len()]);
        for b in &mut got[at..at + data.len()] {
            assert!(!*b, "handed over twice");
            *b = true;
        }
    }

    /// Chunks in any order, of odd sizes: each goes out as soon as it makes a
    /// whole run, wherever it is, and in the end all of the file has.
    #[test]
    fn runs_go_out_as_they_land() {
        let file = file(40_000);
        let cuts = [0, 3_000, 9_999, 10_000, 27_123, 40_000];
        let mut got = vec![false; file.len()];
        let mut runs = Runs::new(file.len() as u64);
        for i in [3, 1, 4, 0, 2] {
            let (from, to) = (cuts[i], cuts[i + 1]);
            runs.arrived(from as u64, &file[from..to], 8192, |d, o| {
                take(&file, &mut got, d, o);
                true
            })
            .unwrap();
            if i == 3 {
                // Before anything from the start has come.
                assert!(got[12_288..24_576].iter().all(|b| *b));
                assert!(!got[0]);
            }
        }
        runs.finished(8192, |_, _| panic!("nothing left")).unwrap();
        assert!(got.iter().all(|b| *b));
    }

    /// What is refused stays, and goes to the next one that takes it.
    #[test]
    fn refused_runs_are_offered_again() {
        let file = file(20_000);
        let mut got = vec![false; file.len()];
        let mut runs = Runs::new(file.len() as u64);
        let mut taken = 0;
        runs.arrived(0, &file, 4096, |d, o| {
            taken += 1;
            if taken > 2 {
                return false;
            }
            take(&file, &mut got, d, o);
            true
        })
        .unwrap();
        assert_eq!(runs.handed(), 8192);
        assert!(Runs::new(1).finished(4096, |_, _| true).is_err(), "a gap");
        runs.finished(4096, |d, o| {
            take(&file, &mut got, d, o);
            true
        })
        .unwrap();
        assert!(got.iter().all(|b| *b));
    }

    #[test]
    fn a_download_nothing_takes_gives_up() {
        let mut runs = Runs::new(2 * HELD as u64);
        let chunk = vec![0; HELD / 2];
        for i in 0..2 {
            runs.arrived(i * chunk.len() as u64, &chunk, 4096, |_, _| false)
                .unwrap();
        }
        assert!(
            runs.arrived(HELD as u64, &chunk, 4096, |_, _| false)
                .is_err()
        );
    }
}
