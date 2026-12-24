/// Whether a file that starts with `head` is text: UTF-8, or Latin-1 with no control bytes. The
/// read may have stopped inside a character.
pub(crate) fn is_text(head: &[u8]) -> bool {
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() || head.iter().all(|&b| latin1_text_byte(b)),
    }
}

fn latin1_text_byte(b: u8) -> bool {
    match b {
        b'\t' | b'\n' | b'\r' | 0x0c | 0x1b => true,
        0x00..=0x1f | 0x7f..=0x9f => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::is_text;

    #[test]
    fn text_is_told_from_binary() {
        assert!(is_text(b"one\ntwo") && is_text(b"") && is_text(b"\xef\xbb\xbfhi"));
        assert!(is_text(b"caf\xe9\n"), "Latin-1");
        assert!(is_text(&"a\u{e9}".as_bytes()[..2]), "cut inside a character");
        assert!(!is_text(b"abc\0def") && !is_text(b"abc\x01\x02\xff"));
    }
}
