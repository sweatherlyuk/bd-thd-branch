//! Incremental reader over an ordered sequence of source segments.
//!
//! Reads are presented as one logical byte stream. When the current file reaches
//! EOF, the next file is opened lazily and reading continues into the caller's
//! buffer. In particular, `read_exact` can complete a transport packet whose
//! bytes are split across two source files. No segment contents are concatenated
//! or retained in memory.

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// A lazy, forward-only reader over multiple files treated as one byte stream.
///
/// The reader owns only the current file handle and the list of paths. It does
/// not pre-open or buffer the remaining files. Empty files are skipped.
#[derive(Debug)]
pub struct SegmentedReader {
    paths: Vec<PathBuf>,
    next_path: usize,
    current: Option<File>,
}

impl SegmentedReader {
    /// Create a reader over the supplied paths, in the order given.
    ///
    /// Files are opened only when the reader reaches them, so an empty path
    /// list is a valid empty stream and later open errors are reported by
    /// `Read::read`.
    pub fn new<I, P>(paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        Self {
            paths: paths.into_iter().map(|path| path.as_ref().to_path_buf()).collect(),
            next_path: 0,
            current: None,
        }
    }

    /// Number of source files in this logical stream.
    pub fn segment_count(&self) -> usize {
        self.paths.len()
    }

    /// Zero-based index of the file currently being read, or `None` before
    /// the first file is opened or after the logical stream is exhausted.
    pub fn current_segment_index(&self) -> Option<usize> {
        self.current.as_ref().map(|_| self.next_path.saturating_sub(1))
    }

    fn open_next(&mut self) -> io::Result<bool> {
        if self.next_path >= self.paths.len() {
            return Ok(false);
        }
        let path = &self.paths[self.next_path];
        let file = File::open(path)?;
        self.next_path += 1;
        self.current = Some(file);
        Ok(true)
    }
}

impl Read for SegmentedReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }

        loop {
            if self.current.is_none() && !self.open_next()? {
                return Ok(0);
            }

            let result = match self.current.as_mut() {
                Some(file) => file.read(output),
                None => unreachable!("a source file was just opened"),
            };

            match result {
                Ok(0) => {
                    // EOF is local to this source file, not to the logical
                    // stream. Drop it and continue with the next segment.
                    self.current = None;
                }
                Ok(count) => return Ok(count),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bd-thd-branch-segmented-reader-{}-{}",
            std::process::id(),
            name
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn read_exact_continues_across_a_segment_boundary() {
        // A synthetic 192-byte M2TS packet split in the middle of its TS
        // header. The packet consumer sees one contiguous packet.
        let mut packet = vec![0x55; 192];
        packet[4] = 0x47;
        packet[5] = 0x01;
        let split = 7;
        let first = temp_file("packet-a", &packet[..split]);
        let second = temp_file("packet-b", &packet[split..]);

        let mut reader = SegmentedReader::new([&first, &second]);
        let mut received = vec![0; packet.len()];
        reader.read_exact(&mut received).unwrap();

        assert_eq!(received, packet);
        let mut trailing = [0u8; 1];
        assert_eq!(reader.read(&mut trailing).unwrap(), 0);

        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
    }

    #[test]
    fn small_reads_and_empty_segments_are_transparent() {
        let first = temp_file("small-a", b"ab");
        let empty = temp_file("small-empty", b"");
        let third = temp_file("small-c", b"cdef");

        let mut reader = SegmentedReader::new([&first, &empty, &third]);
        let mut received = Vec::new();
        let mut chunk = [0u8; 2];
        loop {
            let count = reader.read(&mut chunk).unwrap();
            if count == 0 { break; }
            received.extend_from_slice(&chunk[..count]);
        }

        assert_eq!(received, b"abcdef");
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(empty).unwrap();
        std::fs::remove_file(third).unwrap();
    }

    #[test]
    fn empty_path_list_is_an_empty_stream() {
        let mut reader = SegmentedReader::new(std::iter::empty::<PathBuf>());
        let mut byte = [0u8; 1];
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
    }
}
