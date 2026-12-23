//! Source as text. Old C, Java and PHP files are often not UTF-8; they are in
//! the index like all others and must be readable like all others.

/// `bytes` as text: what is not UTF-8 in them is taken as Latin-1.
pub(crate) fn decode(bytes: Vec<u8>) -> String {
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return text,
        Err(error) => error.into_bytes(),
    };
    let mut text = String::with_capacity(bytes.len() + 16);
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(chunk.invalid().iter().map(|byte| char::from(*byte)));
    }
    text
}

/// [`decode`], and an error for what is no text at all.
pub(crate) fn decode_text(bytes: Vec<u8>) -> std::io::Result<String> {
    if std::str::from_utf8(&bytes).is_err() && bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "a binary file, not text",
        ));
    }
    Ok(decode(bytes))
}

pub(crate) fn read(path: &std::path::Path) -> std::io::Result<String> {
    decode_text(std::fs::read(path)?)
}

/// `text` in the encoding of `content`: Latin-1 for a file that is Latin-1, so
/// that an edit finds what a read showed and leaves the file in one encoding.
pub(crate) fn encode_like(content: &[u8], text: &[u8]) -> Vec<u8> {
    let is_utf8 = |chunk: std::str::Utf8Chunk| !chunk.valid().is_ascii();
    if text.is_ascii() || std::str::from_utf8(content).is_ok() || content.utf8_chunks().any(is_utf8)
    {
        return text.to_vec();
    }
    let latin = std::str::from_utf8(text).ok().and_then(|text| {
        text.chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect()
    });
    latin.unwrap_or_else(|| text.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_1_is_text_and_a_binary_is_not() {
        assert_eq!(decode_text(b"gr\xf6\xdfe\n".to_vec()).unwrap(), "größe\n");
        assert_eq!(decode("größe".into()), "größe");
        // One stray byte does not spoil the rest.
        assert_eq!(decode(b"gr\xc3\xb6\xdfe".to_vec()), "größe");
        assert_eq!(encode_like(b"gr\xf6\xdfe", "ü".as_bytes()), b"\xfc");
        assert_eq!(encode_like(b"gr\xf6\xdfe", "€".as_bytes()), "€".as_bytes());
        assert_eq!(
            encode_like("größe".as_bytes(), "ü".as_bytes()),
            "ü".as_bytes()
        );
        assert!(decode_text(b"\x7fELF\0\0\xff\xfe".to_vec()).is_err());
    }
}
