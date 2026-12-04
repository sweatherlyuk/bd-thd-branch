use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaylistStream {
    pub category: String,
    pub index: usize,
    pub stream_type: u8,
    pub pid: Option<u16>,
    pub subpath_id: Option<u8>,
    pub subclip_id: Option<u8>,
    pub coding_type: Option<u8>,
    pub language: Option<String>,
}
fn take<'a>(data: &'a [u8], pos: &mut usize, count: usize, end: usize) -> Result<&'a [u8]> {
    let next = pos.checked_add(count).context("STN offset overflow")?;
    ensure!(next <= end && next <= data.len(), "truncated MPLS STN table at byte {}", *pos);
    let out = &data[*pos..next]; *pos = next; Ok(out)
}
fn u16_at(data: &[u8], pos: &mut usize, end: usize) -> Result<u16> {
    let b = take(data, pos, 2, end)?; Ok(u16::from_be_bytes([b[0], b[1]]))
}
/// Parse the per-PlayItem STN table. start points to its length field.
pub fn parse_stn_table(data: &[u8], start: usize, item_end: usize) -> Result<Vec<PlaylistStream>> {
    let mut pos = start;
    let len = u16_at(data, &mut pos, item_end)? as usize;
    let end = pos.checked_add(len).context("STN table length overflow")?;
    ensure!(end <= item_end && end <= data.len(), "STN table extends beyond its PlayItem");
    ensure!(len >= 14, "STN table is shorter than its 14-byte header");
    take(data, &mut pos, 2, end)?;
    let counts = take(data, &mut pos, 8, end)?;
    let categories = [
        ("primary_video", counts[0] as usize), ("primary_audio", counts[1] as usize),
        ("presentation_graphics", counts[2] as usize), ("interactive_graphics", counts[3] as usize),
        ("secondary_audio", counts[4] as usize), ("secondary_video", counts[5] as usize),
        ("pip_presentation_graphics", counts[6] as usize), ("dolby_vision", counts[7] as usize),
    ];
    take(data, &mut pos, 4, end)?;
    let mut result = Vec::new();
    for (category, count) in categories {
        for index in 0..count {
            let entry_len = take(data, &mut pos, 1, end)?[0] as usize;
            ensure!(entry_len >= 1, "empty STN stream_entry");
            let entry_end = pos.checked_add(entry_len).context("stream_entry length overflow")?;
            ensure!(entry_end <= end, "STN stream_entry exceeds table bounds");
            let entry = take(data, &mut pos, entry_len, end)?;
            let stream_type = entry[0];
            let (pid, subpath_id, subclip_id) = match stream_type {
                0x01 => { ensure!(entry.len() >= 3, "short main-clip stream_entry"); (Some(u16::from_be_bytes([entry[1], entry[2]])), None, None) }
                0x02 => { ensure!(entry.len() >= 5, "short subpath/subclip stream_entry"); (Some(u16::from_be_bytes([entry[3], entry[4]])), Some(entry[1]), Some(entry[2])) }
                0x03 | 0x04 => { ensure!(entry.len() >= 4, "short subpath stream_entry"); (Some(u16::from_be_bytes([entry[2], entry[3]])), Some(entry[1]), None) }
                _ => (None, None, None),
            };
            let attr_len = take(data, &mut pos, 1, end)?[0] as usize;
            ensure!(attr_len >= 1, "empty STN stream_attributes");
            let attr = take(data, &mut pos, attr_len, end)?;
            let coding_type = Some(attr[0]);
            let language = if matches!(attr[0], 0x03..=0x04 | 0x80..=0x86 | 0xa1..=0xa2 | 0x90..=0x92) {
                let lang_at = match attr[0] { 0x03..=0x04 | 0x80..=0x86 | 0xa1..=0xa2 => 2, 0x92 => 2, _ => 1 };
                if attr.len() >= lang_at + 3 {
                    let s = String::from_utf8_lossy(&attr[lang_at..lang_at + 3]).to_string();
                    if s.bytes().all(|b| b.is_ascii_alphabetic()) { Some(s) } else { None }
                } else { None }
            } else { None };
            result.push(PlaylistStream { category: category.to_string(), index, stream_type, pid, subpath_id, subclip_id, coding_type, language });
            if category == "secondary_audio" {
                let refs = take(data, &mut pos, 2, end)?[0] as usize;
                take(data, &mut pos, refs + (refs % 2), end)?;
            } else if category == "secondary_video" {
                for _ in 0..2 {
                    let refs = take(data, &mut pos, 2, end)?[0] as usize;
                    take(data, &mut pos, refs + (refs % 2), end)?;
                }
            }
        }
    }
    Ok(result)
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_primary_audio_truehd_pid() {
        let mut data = vec![0u8; 2];
        data.extend_from_slice(&[0, 0]); // reserved
        data.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // one primary audio
        data.extend_from_slice(&[0, 0, 0, 0]); // reserved
        data.extend_from_slice(&[3, 1, 0x11, 0x00]); // stream entry: main clip PID
        data.extend_from_slice(&[5, 0x83, 0x11, b'e', b'n', b'g']); // TrueHD attrs
        let length = (data.len() - 2) as u16;
        data[0..2].copy_from_slice(&length.to_be_bytes());
        let parsed = parse_stn_table(&data, 0, data.len()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].category, "primary_audio");
        assert_eq!(parsed[0].pid, Some(0x1100));
        assert_eq!(parsed[0].coding_type, Some(0x83));
        assert_eq!(parsed[0].language.as_deref(), Some("eng"));
    }
    #[test]
    fn rejects_stn_table_outside_item() {
        assert!(parse_stn_table(&[0, 20, 0], 0, 3).is_err());
    }
}
