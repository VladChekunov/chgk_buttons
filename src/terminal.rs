//! Декодирование потока байтов и буферы текста/hex-дампа для терминала.

use std::fmt::Write as _;

/// Потоковый декодер UTF-8.
///
/// Байты от Serial Port приходят произвольными кусками, поэтому многобайтовый
/// символ может быть разорван между двумя чтениями. Незавершённая
/// последовательность остаётся в буфере до следующего вызова, а некорректные
/// байты заменяются на `U+FFFD`.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decode(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();

        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.pending[..valid_up_to])
                            .expect("from_utf8 сообщил корректный префикс");
                        out.push_str(valid);
                    }

                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..valid_up_to + invalid_len);
                        }
                        None => {
                            // В конце буфера неполная, но пока корректная
                            // многобайтовая последовательность — ждём продолжение.
                            self.pending.drain(..valid_up_to);
                            break;
                        }
                    }
                }
            }
        }

        out
    }
}

/// Текстовый буфер вывода с ограничением размера.
///
/// Переводит `\r\n` и одиночные `\r` в `\n`, а управляющие символы (например,
/// `NUL` при неверной скорости порта) показывает в виде `\x00`, чтобы данные
/// не пропадали бесследно. При переполнении удаляет старую часть текста по
/// границе символа.
#[derive(Debug)]
pub struct Terminal {
    text: String,
    pending_cr: bool,
    max_bytes: usize,
}

impl Terminal {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            pending_cr: false,
            max_bytes: max_bytes.max(16),
        }
    }

    pub fn push_str(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }

        for ch in chunk.chars() {
            if self.pending_cr {
                self.pending_cr = false;
                if ch == '\n' {
                    self.text.push('\n');
                    continue;
                }
                self.text.push('\n');
            }

            match ch {
                '\r' => self.pending_cr = true,
                '\n' | '\t' => self.text.push(ch),
                c if c.is_control() => {
                    let code = c as u32;
                    if code <= 0xFF {
                        let _ = write!(self.text, "\\x{code:02X}");
                    } else {
                        let _ = write!(self.text, "\\u{{{code:04X}}}");
                    }
                }
                c => self.text.push(c),
            }
        }

        if self.text.len() > self.max_bytes {
            self.trim();
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.pending_cr = false;
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn trim(&mut self) {
        // Оставляем примерно 3/4 лимита, чтобы не делать drain на каждом чтении.
        let target = self.max_bytes * 3 / 4;
        let mut cut = self.text.len() - target;
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
    }
}

/// Кольцевой буфер последних принятых байтов и его hex-представление.
#[derive(Debug)]
pub struct HexDump {
    bytes: Vec<u8>,
    total: u64,
    max_bytes: usize,
    cached: String,
    dirty: bool,
}

impl HexDump {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            total: 0,
            max_bytes: max_bytes.max(16),
            cached: String::new(),
            dirty: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        self.total = self.total.saturating_add(data.len() as u64);
        self.bytes.extend_from_slice(data);

        if self.bytes.len() > self.max_bytes {
            let excess = self.bytes.len() - self.max_bytes;
            self.bytes.drain(..excess);
        }

        self.dirty = true;
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
        self.total = 0;
        self.cached.clear();
        self.dirty = false;
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn as_str(&mut self) -> &str {
        if self.dirty {
            self.rebuild();
        }
        &self.cached
    }

    fn rebuild(&mut self) {
        let base_offset = self.total - self.bytes.len() as u64;
        let mut out = String::with_capacity(self.bytes.len() / 16 * 80 + 80);

        for (row, chunk) in self.bytes.chunks(16).enumerate() {
            let offset = base_offset + (row * 16) as u64;
            let _ = write!(out, "{offset:08X}  ");

            for index in 0..16 {
                if let Some(byte) = chunk.get(index) {
                    let _ = write!(out, "{byte:02X} ");
                } else {
                    out.push_str("   ");
                }
                if index == 7 {
                    out.push(' ');
                }
            }

            out.push(' ');
            for &byte in chunk {
                out.push(if (0x20..=0x7E).contains(&byte) {
                    byte as char
                } else {
                    '.'
                });
            }
            out.push('\n');
        }

        self.cached = out;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_split_multibyte_character() {
        let mut decoder = Utf8StreamDecoder::new();
        let text = "Привет, мир!";
        let bytes = text.as_bytes();

        // Разрезаем прямо посреди двухбайтовой буквы «П».
        let first = &bytes[..1];
        let second = &bytes[1..];

        assert_eq!(decoder.decode(first), "");
        assert_eq!(decoder.decode(second), text);
    }

    #[test]
    fn replaces_invalid_bytes_without_losing_valid_ones() {
        let mut decoder = Utf8StreamDecoder::new();
        let decoded = decoder.decode(&[b'o', b'k', 0xFF, b'!', 0xD0]);
        assert_eq!(decoded, "ok\u{FFFD}!");

        // Незавершённая последовательность 0xD0 + 'a' становится заменой,
        // а следующий за ней корректный байт сохраняется.
        let decoded = decoder.decode(b"a");
        assert_eq!(decoded, "\u{FFFD}a");
    }

    #[test]
    fn normalizes_line_endings_across_chunks() {
        let mut terminal = Terminal::new(1024);
        terminal.push_str("one\r");
        terminal.push_str("\ntwo\rthree\n");

        assert_eq!(terminal.as_str(), "one\ntwo\nthree\n");
    }

    #[test]
    fn shows_control_characters_visibly() {
        let mut terminal = Terminal::new(1024);
        terminal.push_str("a\0b\x07c\x1bd\n");

        assert_eq!(terminal.as_str(), "a\\x00b\\x07c\\x1Bd\n");
        assert!(!terminal.is_empty());
    }

    #[test]
    fn shows_nul_only_stream_instead_of_hiding_it() {
        let mut terminal = Terminal::new(1024);
        terminal.push_str("\0\0");

        assert_eq!(terminal.as_str(), "\\x00\\x00");
    }

    #[test]
    fn trims_oldest_text_on_char_boundary() {
        let mut terminal = Terminal::new(32);
        terminal.push_str(&"я".repeat(100));

        assert!(terminal.as_str().len() <= 32);
        assert!(!terminal.as_str().is_empty());
        assert!(terminal.as_str().chars().all(|c| c == 'я'));
    }

    #[test]
    fn hex_dump_formats_bytes_and_ascii() {
        let mut hex = HexDump::new(1024);
        hex.push(b"Hi!");

        let text = hex.as_str();
        assert!(text.starts_with("00000000  48 69 21 "));
        assert!(text.trim_end().ends_with("Hi!"));
    }

    #[test]
    fn hex_dump_keeps_newest_bytes_with_correct_offsets() {
        let mut hex = HexDump::new(16);
        hex.push(&[b'A'; 24]);

        let text = hex.as_str().to_owned();
        assert!(text.starts_with("00000008  "), "{text}");
        assert!(text.lines().count() == 1);

        hex.clear();
        assert!(hex.is_empty());
        assert_eq!(hex.as_str(), "");
    }
}
