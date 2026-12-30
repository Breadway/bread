//! The GNU build-id of a program, which its debug symbols are kept under.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Notes are tiny. A larger one is not worth reading.
const MAX_NOTES: u64 = 64 * 1024;

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

/// `None` if the file is no 64-bit little-endian ELF file, or has no build-id.
pub fn build_id(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut head = [0; 64];
    file.read_exact_at(&mut head, 0).ok()?;
    if head[..6] != *b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, size) = (number(&head[32..40]), number(&head[54..56]));
    for n in 0..number(&head[56..58]) {
        let mut part = [0; 56];
        let at = table.checked_add(n * size)?;
        file.read_exact_at(&mut part, at).ok()?;
        let (kind, start, len) = (
            number(&part[..4]),
            number(&part[8..16]),
            number(&part[32..40]),
        );
        // PT_NOTE
        if kind != 4 || len > MAX_NOTES {
            continue;
        }
        let mut notes = vec![0; len as usize];
        file.read_exact_at(&mut notes, start).ok()?;
        if let Some(id) = in_notes(&notes) {
            return Some(hex::encode(id));
        }
    }
    None
}

fn in_notes(mut notes: &[u8]) -> Option<&[u8]> {
    while notes.len() >= 12 {
        let sizes = (number(&notes[..4]) as usize, number(&notes[4..8]) as usize);
        let kind = number(&notes[8..12]);
        let name_end = 12 + sizes.0.checked_next_multiple_of(4)?;
        let end = name_end.checked_add(sizes.1)?;
        let (name, id) = (notes.get(12..12 + sizes.0)?, notes.get(name_end..end)?);
        // NT_GNU_BUILD_ID
        if kind == 3 && name == b"GNU\0" {
            return Some(id);
        }
        notes = notes.get(end.checked_next_multiple_of(4)?..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_is_found_behind_other_notes() {
        let note = |kind: u32, name: &[u8], data: &[u8]| {
            let mut n = Vec::new();
            for number in [name.len() as u32, data.len() as u32, kind] {
                n.extend(number.to_le_bytes());
            }
            for part in [name, data] {
                n.extend(part);
                n.resize(n.len().next_multiple_of(4), 0);
            }
            n
        };
        let mut notes = note(1, b"other\0", &[9, 9, 9]);
        notes.extend(note(3, b"GNU\0", &[0xab, 0xcd]));
        assert_eq!(in_notes(&notes), Some(&[0xab, 0xcd][..]));
        assert_eq!(in_notes(&notes[..20]), None);
        assert_eq!(in_notes(&[0xff; 40]), None);
    }

    #[test]
    fn what_is_no_program_has_none() {
        assert_eq!(build_id(Path::new("/etc/os-release")), None);
        assert_eq!(build_id(Path::new("/nowhere")), None);
    }
}
