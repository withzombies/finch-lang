//! Preflight borrowed DNS packets before handing them to the record parser.
//! Validate declared counts and byte extents before allocating from them.

use super::resolver::ResolveError;

pub(crate) fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    count: usize,
) -> Result<&'a [u8], ResolveError> {
    let end = cursor
        .checked_add(count)
        .ok_or(ResolveError::ProtocolError)?;
    let part = bytes.get(*cursor..end).ok_or(ResolveError::ProtocolError)?;
    *cursor = end;
    Ok(part)
}

#[cfg(feature = "batteries")]
pub(crate) fn word(bytes: &[u8], cursor: &mut usize) -> Result<u16, ResolveError> {
    let part = take(bytes, cursor, 2)?;
    Ok(u16::from_be_bytes([part[0], part[1]]))
}

#[cfg(feature = "batteries")]
fn skip_name(bytes: &[u8], cursor: &mut usize) -> Result<(), ResolveError> {
    let mut offset = *cursor;
    let mut resume = None;
    let mut expanded = 0;
    let mut jumps = 0;
    loop {
        let start = offset;
        let lead = take(bytes, &mut offset, 1)?[0];
        match lead {
            0 => {
                *cursor = resume.unwrap_or(offset);
                return Ok(());
            }
            1..=63 => {
                expanded += usize::from(lead) + 1;
                if expanded >= 255 {
                    return Err(ResolveError::ProtocolError);
                }
                take(bytes, &mut offset, usize::from(lead))?;
            }
            192..=255 => {
                let tail = take(bytes, &mut offset, 1)?[0];
                let target = usize::from(u16::from_be_bytes([lead & 63, tail]));
                jumps += 1;
                if !(12..start).contains(&target) || jumps > 32 {
                    return Err(ResolveError::ProtocolError);
                }
                resume.get_or_insert(offset);
                offset = target;
            }
            _ => return Err(ResolveError::ProtocolError),
        }
    }
}

/// A truncated UDP packet can end in the middle of an answer. Accept its
/// question for validation, then retry exactly once over TCP.
#[cfg(feature = "batteries")]
pub(super) fn inspect(bytes: &[u8], id: u16) -> Result<bool, ResolveError> {
    let mut pos = 0;
    if bytes.len() > 65_535 || word(bytes, &mut pos)? != id {
        return Err(ResolveError::ProtocolError);
    }
    let flags = word(bytes, &mut pos)?;
    if flags & 0xf840 != 0x8000 || word(bytes, &mut pos)? != 1 {
        return Err(ResolveError::ProtocolError);
    }
    let mut count = 0usize;
    for _ in 0..3 {
        count += usize::from(word(bytes, &mut pos)?);
    }
    if count > 256 {
        return Err(ResolveError::ProtocolError);
    }
    skip_name(bytes, &mut pos)?;
    take(bytes, &mut pos, 4)?;
    if flags & 0x0200 != 0 {
        return Ok(true);
    }
    for _ in 0..count {
        skip_name(bytes, &mut pos)?;
        let ty = word(bytes, &mut pos)?;
        take(bytes, &mut pos, 6)?;
        let size = usize::from(word(bytes, &mut pos)?);
        let mut data = pos;
        take(bytes, &mut pos, size)?;
        match ty {
            1 if size != 4 => return Err(ResolveError::ProtocolError),
            28 if size != 16 => return Err(ResolveError::ProtocolError),
            5 | 12 | 15 | 33 => {
                if ty == 15 {
                    take(bytes, &mut data, 2)?;
                }
                if ty == 33 {
                    take(bytes, &mut data, 6)?;
                }
                skip_name(bytes, &mut data)?;
                if data != pos {
                    return Err(ResolveError::ProtocolError);
                }
            }
            16 => {
                if size == 0 {
                    return Err(ResolveError::ProtocolError);
                }
                while data < pos {
                    let len = take(bytes, &mut data, 1)?[0];
                    take(bytes, &mut data, usize::from(len))?;
                }
                if data != pos {
                    return Err(ResolveError::ProtocolError);
                }
            }
            _ => {}
        }
    }
    if pos != bytes.len() {
        return Err(ResolveError::ProtocolError);
    }
    Ok(false)
}

#[cfg(all(feature = "batteries", test))]
mod tests {
    use super::*;

    #[test]
    fn malformed_compression_counts_lengths_and_suffixes_are_rejected() {
        let question = [
            0, 1, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1, 0, 1,
        ];
        assert_eq!(inspect(&question, 1), Ok(false));
        for n in 0..question.len() {
            assert!(inspect(&question[..n], 1).is_err());
        }
        let mut bytes = question.to_vec();
        bytes.push(0);
        assert!(inspect(&bytes, 1).is_err());
        let mut bytes = question;
        bytes[6] = 2;
        assert!(inspect(&bytes, 1).is_err());
        for suffix in [
            vec![0xc0, 12],
            vec![0xc0, 0],
            vec![0xc0, 16],
            vec![1, b'a', 0xc0, 12],
            vec![0x40],
            vec![0x80],
        ] {
            let mut msg = question[..12].to_vec();
            msg.extend(suffix);
            msg.extend([0, 1, 0, 1]);
            assert!(inspect(&msg, 1).is_err());
        }
        let mut packet = question.to_vec();
        packet[7] = 1;
        packet.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4, 127, 0, 0, 1]);
        assert_eq!(inspect(&packet, 1), Ok(false));
        for n in question.len()..packet.len() {
            assert!(inspect(&packet[..n], 1).is_err());
        }
    }
}
