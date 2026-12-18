//! Console pagination shared by the indexed native registry and buffered WASI
//! executions. Both modes report coordinates in the original UTF-8 byte stream.
use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// Maximum bytes assembled into one console-output response.
pub const MAX_CONSOLE_OUTPUT_PAGE_BYTES: u64 = 1024 * 1024;
/// Maximum logical lines selected by one console-output response.
pub const MAX_CONSOLE_OUTPUT_PAGE_LINES: u64 = 10_000;

host_record! {
    /// A page of console output, including both line and byte coordinates.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct ConsoleOutputPage {
        pub data: String,

        // Line coordinates
        pub start_line: u64,
        pub end_line: u64,
        pub next_line_offset: u64,
        pub total_lines: u64,

        // Byte coordinates
        pub start_byte: u64,
        pub end_byte: u64,
        pub next_byte_offset: u64,
        pub total_bytes: u64,

        pub has_more: bool,
    }
}

/// The native source reads page metadata from an index and fetches the blob
/// only for selected pages. A buffered execution lends its bytes directly.
pub(crate) trait ConsoleChunk {
    fn length(&self) -> u64;
    fn newlines(&self) -> u64;
    fn ends_with_newline(&self) -> bool;
    fn bytes(&self) -> Result<Cow<'_, [u8]>, String>;
}

impl ConsoleChunk for &str {
    fn length(&self) -> u64 {
        self.len() as u64
    }

    fn newlines(&self) -> u64 {
        self.as_bytes().iter().filter(|&&b| b == b'\n').count() as u64
    }

    fn ends_with_newline(&self) -> bool {
        self.ends_with('\n')
    }

    fn bytes(&self) -> Result<Cow<'_, [u8]>, String> {
        Ok(Cow::Borrowed(self.as_bytes()))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OutputQuery {
    pub line_offset: Option<u64>,
    pub line_limit: Option<u64>,
    pub byte_offset: Option<u64>,
    pub byte_limit: Option<u64>,
}

impl OutputQuery {
    /// Include the final console separator. Byte pages preserve it and line
    /// pages drop one separator, even if the message itself ends in a newline.
    pub fn read_text(&self, raw: &str) -> Result<ConsoleOutputPage, String> {
        self.read(|| std::iter::once(Ok(raw)))
    }

    /// Scan the same snapshot twice, first for totals and then for the range.
    /// Never collect the source pages into an unbounded in-memory buffer.
    pub(crate) fn read<P: ConsoleChunk, I: Iterator<Item = Result<P, String>>>(
        &self,
        pages: impl Fn() -> I,
    ) -> Result<ConsoleOutputPage, String> {
        let mut total_bytes = 0u64;
        let mut total_lines = 0u64;
        let mut unterminated = false;
        for page in pages() {
            let page = page?;
            total_bytes = total_bytes
                .checked_add(page.length())
                .ok_or("console length overflow")?;
            total_lines = total_lines
                .checked_add(page.newlines())
                .ok_or("console line count overflow")?;
            if page.length() > 0 {
                unterminated = !page.ends_with_newline();
            }
        }

        let totals = Totals {
            total_bytes,
            total_lines,
            unterminated,
        };
        match self.byte_offset {
            Some(offset) => ByteRange {
                offset,
                limit: self
                    .byte_limit
                    .unwrap_or(4096)
                    .min(MAX_CONSOLE_OUTPUT_PAGE_BYTES),
            }
            .select(pages(), totals),
            None => LineRange {
                offset: self.line_offset.unwrap_or(1),
                limit: self
                    .line_limit
                    .unwrap_or(100)
                    .min(MAX_CONSOLE_OUTPUT_PAGE_LINES),
            }
            .select(pages(), totals),
        }
    }
}

struct Totals {
    total_bytes: u64,
    total_lines: u64,
    unterminated: bool,
}

trait Pagination {
    fn select<P: ConsoleChunk>(
        self,
        pages: impl Iterator<Item = Result<P, String>>,
        totals: Totals,
    ) -> Result<ConsoleOutputPage, String>;
}

struct ByteRange {
    offset: u64,
    limit: u64,
}

impl Pagination for ByteRange {
    fn select<P: ConsoleChunk>(
        self,
        pages: impl Iterator<Item = Result<P, String>>,
        totals: Totals,
    ) -> Result<ConsoleOutputPage, String> {
        let Totals {
            total_lines,
            total_bytes,
            ..
        } = totals;
        let start = self.offset.min(total_bytes);
        let end = start.saturating_add(self.limit).min(total_bytes);
        let mut offset = 0u64;
        let mut previous_lines = 0u64;
        let mut start_line = total_lines
            .checked_add(1)
            .ok_or("console line count overflow")?;
        let mut end_line = start_line;
        let mut output = Vec::new();
        let mut found = false;
        for page in pages {
            let page = page?;
            let page_end = offset + page.length();
            if page_end <= start {
                previous_lines += page.newlines();
                offset = page_end;
                continue;
            }
            if offset >= end && (found || start != end) {
                break;
            }
            let bytes = page.bytes()?;
            let left = start.saturating_sub(offset).min(page.length()) as usize;
            let right = end.saturating_sub(offset).min(page.length()) as usize;
            if !found {
                start_line = previous_lines
                    + bytes[..left].iter().filter(|&&b| b == b'\n').count() as u64
                    + 1;
                found = true;
            }
            end_line =
                previous_lines + bytes[..right].iter().filter(|&&b| b == b'\n').count() as u64 + 1;
            output.extend_from_slice(&bytes[left..right]);
            previous_lines += page.newlines();
            offset = page_end;
            if page_end >= end {
                break;
            }
        }
        Ok(ConsoleOutputPage {
            data: String::from_utf8_lossy(&output).into_owned(),
            start_line,
            end_line,
            next_line_offset: end_line,
            total_lines,
            start_byte: start,
            end_byte: end,
            next_byte_offset: end,
            total_bytes,
            has_more: end < total_bytes,
        })
    }
}

struct LineRange {
    offset: u64,
    limit: u64,
}

impl Pagination for LineRange {
    fn select<P: ConsoleChunk>(
        self,
        pages: impl Iterator<Item = Result<P, String>>,
        totals: Totals,
    ) -> Result<ConsoleOutputPage, String> {
        let Totals {
            total_lines,
            total_bytes,
            unterminated,
        } = totals;
        let line_offset = self.offset;
        let limit = self.limit;
        let skip = line_offset.saturating_sub(1);
        let logical_lines = total_lines
            .checked_add(u64::from(unterminated))
            .ok_or("console line count overflow")?;
        if skip >= logical_lines {
            return Ok(ConsoleOutputPage {
                data: String::new(),
                start_line: 0,
                end_line: 0,
                next_line_offset: 1,
                total_lines,
                start_byte: total_bytes,
                end_byte: total_bytes,
                next_byte_offset: total_bytes,
                total_bytes,
                has_more: false,
            });
        }
        let mut remaining = skip;
        let mut offset = 0u64;
        let mut start_byte = None;
        let mut end_byte = 0u64;
        let mut output = Vec::new();
        let mut selected_lines = 0u64;
        let mut response_full = false;
        for page in pages {
            let page = page?;
            let newlines = page.newlines();
            if start_byte.is_none()
                && (remaining > newlines
                    || (remaining > 0 && remaining == newlines && page.ends_with_newline()))
            {
                remaining -= newlines;
                offset += page.length();
                continue;
            }
            let bytes = page.bytes()?;
            let mut local = 0;
            if start_byte.is_none() {
                while remaining > 0 {
                    let next = bytes[local..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .ok_or("invalid console newline index")?;
                    local += next + 1;
                    remaining -= 1;
                }
                start_byte = Some(offset + local as u64);
                end_byte = offset + local as u64;
            }
            if limit == 0 {
                break;
            }
            while local < bytes.len() {
                if output.len() == MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize {
                    response_full = true;
                    break;
                }
                let byte = bytes[local];
                output.push(byte);
                local += 1;
                end_byte = offset + local as u64;
                if byte == b'\n' {
                    selected_lines += 1;
                    if selected_lines == limit {
                        break;
                    }
                }
            }
            if selected_lines == limit {
                break;
            }
            if response_full
                || (output.len() == MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize
                    && end_byte < total_bytes)
            {
                response_full = true;
                break;
            }
            offset += page.length();
        }
        if response_full && output.last() != Some(&b'\n') {
            let Some(last_newline) = output.iter().rposition(|&byte| byte == b'\n') else {
                return Err(format!(
                    "console line exceeds the {} byte response limit; use byte_offset pagination",
                    MAX_CONSOLE_OUTPUT_PAGE_BYTES
                ));
            };
            output.truncate(last_newline + 1);
            end_byte = start_byte.unwrap_or(total_bytes) + output.len() as u64;
            selected_lines = output.iter().filter(|&&byte| byte == b'\n').count() as u64;
        }
        if !output.is_empty() && output.last() != Some(&b'\n') {
            selected_lines += 1;
        }
        if output.last() == Some(&b'\n') {
            output.pop();
        }
        let start_line = if selected_lines == 0 { 0 } else { line_offset };
        let end_line = if selected_lines == 0 {
            0
        } else {
            start_line + selected_lines - 1
        };
        let start_byte = start_byte.unwrap_or(total_bytes);
        Ok(ConsoleOutputPage {
            data: String::from_utf8_lossy(&output).into_owned(),
            start_line,
            end_line,
            next_line_offset: if selected_lines == 0 { 1 } else { end_line + 1 },
            total_lines,
            start_byte,
            end_byte,
            next_byte_offset: end_byte,
            total_bytes,
            has_more: skip + selected_lines < logical_lines,
        })
    }
}
