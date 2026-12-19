//! Byte lexer for SQL dump syntax. ASCII punctuation is identical in UTF-8
//! and Windows-1251. Decode identifiers and selected cells only after assembly.

use crate::csv::{decode_bytes, UTF8_BOM};
use crate::storage::{Encoding, Reader, Source};
use anyhow::{bail, ensure, Context, Result};
use memchr::{memchr, memchr2};
use std::sync::Arc;

const PIECE: usize = 64 * 1024;
const NAME_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Token {
    Word,
    Identifier,
    String,
    Number,
    Symbol(u8),
    End,
}

/// Bounded read-ahead over a single mmap reader. Refill can split any token,
/// including a comment opener, doubled quote or multibyte character.
pub(super) struct Lexer<'a> {
    reader: Reader,
    length: u64,
    encoding: Encoding,
    base: u64,
    index: usize,
    buffer: Vec<u8>,
    progress: Option<&'a mut dyn FnMut(u64) -> Result<()>>,
    pub start: u64,
    pub token: Token,
    pub text: Vec<u8>,
    pub limit: u64,
}

impl<'a> Lexer<'a> {
    pub fn new(file: &Arc<Source>, progress: Option<&'a mut dyn FnMut(u64) -> Result<()>>) -> Self {
        let mut reader = file.reader();
        reader.set_sequential(progress.is_some());
        if progress.is_some() {
            reader.track_generation();
        }
        Self {
            reader,
            length: file.len,
            encoding: file.options.encoding,
            base: 0,
            index: 0,
            buffer: Vec::with_capacity(PIECE),
            progress,
            start: 0,
            token: Token::End,
            text: Vec::new(),
            limit: u64::MAX,
        }
    }

    pub fn set_sequential(&mut self, enabled: bool) {
        self.reader.set_sequential(enabled);
    }

    pub fn content_digest(&self) -> Option<blake3::Hash> {
        self.reader.content_digest()
    }

    pub fn position(&self) -> u64 {
        self.base + self.index as u64
    }

    pub fn seek(&mut self, offset: u64) {
        if offset >= self.base && offset - self.base <= self.buffer.len() as u64 {
            self.index = (offset - self.base) as usize;
        } else {
            self.base = offset;
            self.index = 0;
            self.buffer.clear();
        }
        self.limit = u64::MAX;
    }

    fn refill(&mut self) -> Result<()> {
        self.base = self.position();
        self.index = 0;
        self.buffer.clear();
        if let Some(report) = &mut self.progress {
            report(self.base)?;
        }
        if self.base < self.length {
            let bytes = self.reader.window_from(self.base)?;
            self.buffer
                .extend_from_slice(&bytes[..bytes.len().min(PIECE)]);
            if self.base == 0
                && self.encoding == Encoding::Utf8
                && self.buffer.starts_with(UTF8_BOM)
            {
                self.index = UTF8_BOM.len();
            }
        }
        Ok(())
    }

    #[inline]
    fn peek(&mut self) -> Result<Option<u8>> {
        ensure!(
            self.position() < self.limit,
            "Превышен лимит размера записи SQL"
        );
        if self.index == self.buffer.len() {
            self.refill()?;
        }
        Ok(self.buffer.get(self.index).copied())
    }

    fn take_if(&mut self, byte: u8) -> Result<bool> {
        let found = self.peek()? == Some(byte);
        self.index += usize::from(found);
        Ok(found)
    }

    fn block_comment(&mut self) -> Result<()> {
        let mut depth = 1_u64;
        while depth > 0 {
            let byte = self.peek()?.context("Незакрытый комментарий SQL")?;
            self.index += 1;
            match byte {
                b'/' if self.take_if(b'*')? => depth += 1,
                b'*' if self.take_if(b'/')? => depth -= 1,
                _ => {}
            }
        }
        Ok(())
    }

    /// Retain doubled delimiters once. Backslash escapes apply only to string
    /// literals. Unknown escape sequences keep the backslash as data.
    fn quoted(&mut self, close: u8, capture: bool) -> Result<()> {
        loop {
            self.peek()?.context("Незакрытая кавычка SQL")?;
            let available = (self.buffer.len() - self.index) as u64;
            let size = available.min(self.limit - self.position()) as usize;
            let piece = &self.buffer[self.index..self.index + size];
            let special = if close == b'\'' {
                memchr2(close, b'\\', piece)
            } else {
                memchr(close, piece)
            };
            let plain = special.unwrap_or(size);
            if capture {
                if close != b'\'' {
                    ensure!(
                        self.text.len() + plain <= NAME_BYTES,
                        "Слишком длинное имя SQL"
                    );
                }
                self.text.extend_from_slice(&piece[..plain]);
            }
            self.index += plain;
            if special.is_none() {
                continue;
            }
            let mut byte = self.buffer[self.index];
            self.index += 1;
            if byte == close {
                if !self.take_if(close)? {
                    return Ok(());
                }
            } else if let Some(next @ (b'\'' | b'\\')) = self.peek()? {
                byte = next;
                self.index += 1;
            }
            if capture {
                if close != b'\'' {
                    ensure!(self.text.len() < NAME_BYTES, "Слишком длинное имя SQL");
                }
                self.text.push(byte);
            }
        }
    }

    fn digits(&mut self, capture: bool) -> Result<bool> {
        let before = self.position();
        while let Some(byte @ b'0'..=b'9') = self.peek()? {
            if capture {
                self.text.push(byte);
            }
            self.index += 1;
        }
        Ok(before != self.position())
    }

    /// Preserve the source spelling and precision of numeric literals.
    fn number(&mut self, initial: u8, capture: bool) -> Result<()> {
        if capture {
            self.text.push(initial);
        }
        let mut digits = self.digits(capture)? || initial.is_ascii_digit();
        if initial != b'.' && self.take_if(b'.')? {
            if capture {
                self.text.push(b'.');
            }
            digits |= self.digits(capture)?;
        }
        ensure!(digits, "Ожидается число SQL");
        if let Some(exponent @ (b'E' | b'e')) = self.peek()? {
            self.index += 1;
            if capture {
                self.text.push(exponent);
            }
            if let Some(sign @ (b'+' | b'-')) = self.peek()? {
                self.index += 1;
                if capture {
                    self.text.push(sign);
                }
            }
            ensure!(self.digits(capture)?, "Некорректная экспонента SQL");
        }
        self.token = Token::Number;
        Ok(())
    }

    /// Advance one token. The catalog pass discards the contents of literals.
    pub fn next(&mut self, capture: bool) -> Result<()> {
        self.text.clear();
        loop {
            let Some(first) = self.peek()? else {
                self.token = Token::End;
                self.start = self.position();
                return Ok(());
            };
            self.start = self.position();
            self.index += 1;
            match first {
                b if b.is_ascii_whitespace() => continue,
                b'-' if self.take_if(b'-')? => {
                    while let Some(b) = self.peek()? {
                        self.index += 1;
                        if matches!(b, b'\n' | b'\r') {
                            break;
                        }
                    }
                    continue;
                }
                b'/' if self.take_if(b'*')? => {
                    self.block_comment()?;
                    continue;
                }
                b'\'' => {
                    self.quoted(b'\'', capture)?;
                    self.token = Token::String;
                }
                b'"' | b'`' | b'[' => {
                    self.quoted(if first == b'[' { b']' } else { first }, true)?;
                    self.token = Token::Identifier;
                }
                b'0'..=b'9' => self.number(first, capture)?,
                b'+' | b'-' | b'.'
                    if matches!(self.peek()?, Some(b'0'..=b'9'))
                        || (first != b'.' && self.peek()? == Some(b'.')) =>
                {
                    self.number(first, capture)?;
                }
                b if word_byte(b) => {
                    self.text.push(b);
                    while let Some(next) = self.peek()? {
                        if !word_byte(next) {
                            break;
                        }
                        ensure!(self.text.len() < NAME_BYTES, "Слишком длинное имя SQL");
                        self.text.push(next);
                        self.index += 1;
                    }
                    self.token = Token::Word;
                }
                _ => self.token = Token::Symbol(first),
            }
            return Ok(());
        }
    }

    pub fn keyword(&self, word: &[u8]) -> bool {
        self.token == Token::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub fn symbol(&self, byte: u8) -> bool {
        self.token == Token::Symbol(byte)
    }

    pub fn identifier(&self) -> Result<String> {
        if !matches!(self.token, Token::Word | Token::Identifier) || self.text.is_empty() {
            bail!("Ожидается имя таблицы или столбца SQL");
        }
        decode_bytes(&self.text, self.encoding)
    }
}

fn word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte >= 128 || matches!(byte, b'_' | b'$' | b'#' | b'@')
}
