//! Incremental reader over an ordered sequence of source segments.
//!
//! Reads are presented as one logical byte stream. When the current file reaches
//! EOF, the next file is opened lazily and reading continues into the caller's
//! buffer. In particular, `read_exact` can complete a transport packet whose
//! bytes are split across two source files. No segment contents are concatenated
//! or retained in memory.

use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

/// A physical source-file transition in the logical byte stream. The logical
/// offset is the exact byte position at which reads move from the outgoing
/// source segment to the incoming one; codec and demux layers can retain this
/// provenance without treating the transition as end-of-stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentBoundary {
    pub logical_offset: u64,
    pub outgoing_segment_index: usize,
    pub incoming_segment_index: usize,
    pub outgoing_path: String,
    pub incoming_path: String,
    /// Logical playlist identity, when supplied by a playlist-aware caller.
    #[serde(default)]
    pub outgoing_play_item_index: Option<usize>,
    #[serde(default)]
    pub incoming_play_item_index: Option<usize>,
    #[serde(default)]
    pub outgoing_clip_id: Option<String>,
    #[serde(default)]
    pub incoming_clip_id: Option<String>,
}

/// One physical source segment with optional logical PlayItem provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentedSource {
    pub path: PathBuf,
    pub play_item_index: Option<usize>,
    pub clip_id: Option<String>,
}

impl SegmentedSource {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self { path: path.as_ref().to_path_buf(), play_item_index: None, clip_id: None }
    }

    pub fn for_play_item(path: impl AsRef<Path>, play_item_index: usize, clip_id: impl Into<String>) -> Self {
        Self { path: path.as_ref().to_path_buf(), play_item_index: Some(play_item_index), clip_id: Some(clip_id.into()) }
    }
}

/// A lazy, forward-only reader over multiple files treated as one byte stream.
///
/// The reader owns only the current file handle and the list of paths. It does
/// not pre-open or buffer the remaining files. Empty files are skipped.
#[derive(Debug)]
pub struct SegmentedReader {
    paths: Vec<PathBuf>,
    next_path: usize,
    current: Option<File>,
    logical_offset: u64,
    boundaries: Vec<SegmentBoundary>,
    play_item_indices: Vec<Option<usize>>,
    clip_ids: Vec<Option<String>>,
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
        Self::with_sources(paths.into_iter().map(|path| SegmentedSource::new(path)))
    }

    /// Create a reader retaining both physical-file and logical PlayItem identity.
    pub fn with_sources<I>(sources: I) -> Self
    where
        I: IntoIterator<Item = SegmentedSource>,
    {
        let sources = sources.into_iter().collect::<Vec<_>>();
        Self {
            paths: sources.iter().map(|source| source.path.clone()).collect(),
            play_item_indices: sources.iter().map(|source| source.play_item_index).collect(),
            clip_ids: sources.iter().map(|source| source.clip_id.clone()).collect(),
            next_path: 0,
            current: None,
            logical_offset: 0,
            boundaries: Vec::new(),
        }
    }

    /// Number of source files in this logical stream.
    pub fn segment_count(&self) -> usize {
        self.paths.len()
    }

    /// Snapshot the ordered physical sources, including their logical playlist
    /// identities. Paths are metadata only; file contents remain lazily read.
    pub fn sources(&self) -> Vec<SegmentedSource> {
        self.paths.iter().enumerate().map(|(index, path)| SegmentedSource {
            path: path.clone(),
            play_item_index: self.play_item_indices[index],
            clip_id: self.clip_ids[index].clone(),
        }).collect()
    }

    /// Logical offsets at which the selected PlayItem identity changes.
    /// File lengths are metadata-only; this does not open or read source payloads.
    /// A transport packet may straddle an offset, so the demuxer applies the
    /// reset before the first packet whose start follows that transition.
    pub fn logical_play_item_boundary_offsets(&self) -> io::Result<Vec<u64>> {
        let mut offsets = Vec::new();
        let mut logical_offset = 0u64;
        for index in 0..self.paths.len() {
            if index > 0
                && self.play_item_indices[index - 1] != self.play_item_indices[index]
                && offsets.last().copied() != Some(logical_offset)
            {
                offsets.push(logical_offset);
            }
            let length = std::fs::metadata(&self.paths[index])?.len();
            logical_offset = logical_offset.checked_add(length)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "segmented source length overflow"))?;
        }
        Ok(offsets)
    }

    /// Physical source transitions encountered so far. These remain available
    /// after EOF and are not hidden by the logical Read interface.
    pub fn segment_boundaries(&self) -> &[SegmentBoundary] {
        &self.boundaries
    }

    /// Number of logical bytes returned to callers so far.
    pub fn logical_offset(&self) -> u64 {
        self.logical_offset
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
        let incoming_index = self.next_path;
        let path = &self.paths[incoming_index];
        let file = File::open(path)?;
        if incoming_index > 0 {
            self.boundaries.push(SegmentBoundary {
                logical_offset: self.logical_offset,
                outgoing_segment_index: incoming_index - 1,
                incoming_segment_index: incoming_index,
                outgoing_path: self.paths[incoming_index - 1].display().to_string(),
                incoming_path: path.display().to_string(),
                outgoing_play_item_index: self.play_item_indices[incoming_index - 1],
                incoming_play_item_index: self.play_item_indices[incoming_index],
                outgoing_clip_id: self.clip_ids[incoming_index - 1].clone(),
                incoming_clip_id: self.clip_ids[incoming_index].clone(),
            });
        }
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
                Ok(count) => {
                    self.logical_offset = self.logical_offset
                        .checked_add(count as u64)
                        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "logical stream offset overflow"))?;
                    return Ok(count);
                },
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
    fn records_physical_boundary_without_ending_the_logical_stream() {
        let first = temp_file("boundary-a", b"abc");
        let second = temp_file("boundary-b", b"defg");
        let mut reader = SegmentedReader::new([&first, &second]);
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();

        assert_eq!(received, b"abcdefg");
        assert_eq!(reader.logical_offset(), 7);
        assert_eq!(reader.segment_boundaries().len(), 1);
        let boundary = &reader.segment_boundaries()[0];
        assert_eq!(boundary.logical_offset, 3);
        assert_eq!(boundary.outgoing_segment_index, 0);
        assert_eq!(boundary.incoming_segment_index, 1);

        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
    }

    #[test]
    fn records_logical_play_item_transition_even_when_clip_path_repeats() {
        let clip = temp_file("same-clip-playitem", b"abcdef");
        let mut reader = SegmentedReader::with_sources([
            SegmentedSource::for_play_item(&clip, 0, "00001"),
            SegmentedSource::for_play_item(&clip, 1, "00001"),
        ]);
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();

        assert_eq!(received, b"abcdefabcdef");
        assert_eq!(reader.segment_boundaries().len(), 1);
        let boundary = &reader.segment_boundaries()[0];
        assert_eq!(boundary.logical_offset, 6);
        assert_eq!(boundary.outgoing_play_item_index, Some(0));
        assert_eq!(boundary.incoming_play_item_index, Some(1));
        assert_eq!(boundary.outgoing_clip_id.as_deref(), Some("00001"));
        assert_eq!(boundary.incoming_clip_id.as_deref(), Some("00001"));

        std::fs::remove_file(clip).unwrap();
    }

    #[test]
    fn empty_path_list_is_an_empty_stream() {
        let mut reader = SegmentedReader::new(std::iter::empty::<PathBuf>());
        let mut byte = [0u8; 1];
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
    }
}
