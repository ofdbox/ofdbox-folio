//! Stream filter decoding shared by both PDF reading backends.

use std::io::Read;
/// Decodes one leading filter of an image filter chain.
pub(crate) fn decode_filter(filter: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    match filter {
        b"FlateDecode" | b"Fl" => {
            let mut decoder = flate2::read::ZlibDecoder::new(data);
            let mut output = Vec::new();
            decoder
                .read_to_end(&mut output)
                .map_err(|error| format!("FlateDecode: {error}"))?;
            Ok(output)
        }
        b"ASCIIHexDecode" | b"AHx" => decode_ascii_hex(data),
        b"ASCII85Decode" | b"A85" => decode_ascii85(data),
        other => Err(format!("{:?}", String::from_utf8_lossy(other))),
    }
}

pub(crate) fn decode_ascii_hex(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::with_capacity(data.len() / 2);
    let mut pending = None;
    for &byte in data {
        match byte {
            b'>' => break,
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | b'\x00' => continue,
            _ => {}
        }
        let value = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            other => return Err(format!("ASCIIHexDecode: invalid digit {other:#x}")),
        };
        match pending.take() {
            Some(high) => output.push(high << 4 | value),
            None => pending = Some(value),
        }
    }
    if let Some(high) = pending {
        output.push(high << 4);
    }
    Ok(output)
}

pub(crate) fn decode_ascii85(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = Vec::with_capacity(data.len() * 4 / 5);
    let mut group = Vec::with_capacity(5);
    for &byte in data {
        match byte {
            b'~' => break,
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | b'\x00' => continue,
            b'z' if group.is_empty() => {
                output.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            b'!'..=b'u' => {}
            other => return Err(format!("ASCII85Decode: invalid byte {other:#x}")),
        }
        group.push(u32::from(byte - b'!'));
        if group.len() == 5 {
            let value = group.iter().fold(0u32, |value, digit| value * 85 + digit);
            output.extend_from_slice(&value.to_be_bytes());
            group.clear();
        }
    }
    if !group.is_empty() {
        let length = group.len();
        while group.len() < 5 {
            group.push(84);
        }
        let value = group.iter().fold(0u32, |value, digit| value * 85 + digit);
        let bytes = value.to_be_bytes();
        output.extend_from_slice(&bytes[..length - 1]);
    }
    Ok(output)
}

