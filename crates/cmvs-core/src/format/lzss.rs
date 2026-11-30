//! Compression and decompression using the CMVS 2048-byte LZSS ring buffer.
//!
//! Higher-level script and save readers apply their own container validation
//! before calling this codec.

// Provenance: docs/references.md. The binary-tree encoder follows CSV2
// (0x140068210 / 0x140067ef0 / 0x1400680b0) and CSS1 (0x14008db90).
use crate::{FormatError, MAX_PAYLOAD};

pub fn decode(input: &[u8], expected: usize) -> Result<Vec<u8>, FormatError> {
    if expected > MAX_PAYLOAD {
        return Err(FormatError(
            "decoded size exceeds research allocation limit",
        ));
    }
    let mut ring = [0u8; 2048];
    let mut write = 0x7df;
    let mut cursor = 0;
    let mut flags = 0u16;
    let mut output = Vec::with_capacity(expected);
    while cursor < input.len() {
        flags >>= 1;
        if flags & 0x100 == 0 {
            flags = u16::from(input[cursor]) | 0xff00;
            cursor += 1;
        }
        if flags & 1 != 0 {
            let value = *input
                .get(cursor)
                .ok_or(FormatError("truncated LZSS literal"))?;
            cursor += 1;
            if output.len() == expected {
                return Err(FormatError("LZSS output exceeds declared size"));
            }
            output.push(value);
            ring[write] = value;
            write = (write + 1) & 0x7ff;
        } else {
            let pair = input
                .get(cursor..cursor + 2)
                .ok_or(FormatError("truncated LZSS reference"))?;
            cursor += 2;
            let offset = usize::from(pair[0]) | (usize::from(pair[1] & 0xe0) << 3);
            let length = usize::from(pair[1] & 31) + 2;
            if length > expected - output.len() {
                return Err(FormatError("LZSS reference exceeds declared size"));
            }
            for i in 0..length {
                let value = ring[(offset + i) & 0x7ff];
                output.push(value);
                ring[write] = value;
                write = (write + 1) & 0x7ff;
            }
        }
    }
    if output.len() != expected {
        return Err(FormatError("LZSS decoded length differs from header"));
    }
    Ok(output)
}

/// Binary search trees over a ring window: `window` bytes, `lookahead` bytes compared.
struct Dictionary {
    window: usize,
    lookahead: usize,
    bytes: Vec<u8>,
    left: Vec<usize>,
    right: Vec<usize>,
    parent: Vec<usize>,
    matched: usize,
    position: usize,
}

impl Dictionary {
    fn new(window: usize, lookahead: usize) -> Self {
        // The value `window` is the empty-link sentinel; right[window + 1 + b] roots byte b.
        Self {
            window,
            lookahead,
            bytes: vec![0; window + lookahead - 1],
            left: vec![window; window + 1],
            right: vec![window; window + 257],
            parent: vec![window; window + 1],
            matched: 0,
            position: 0,
        }
    }
    fn insert(&mut self, node: usize) {
        let nil = self.window;
        self.left[node] = nil;
        self.right[node] = nil;
        self.matched = 0;
        let mut at = nil + 1 + usize::from(self.bytes[node]);
        let mut order = 1i32;
        loop {
            let child = if order >= 0 {
                &mut self.right[at]
            } else {
                &mut self.left[at]
            };
            if *child == nil {
                *child = node;
                self.parent[node] = at;
                return;
            }
            at = *child;
            let mut length = 1;
            while length < self.lookahead {
                order = i32::from(self.bytes[node + length]) - i32::from(self.bytes[at + length]);
                if order != 0 {
                    break;
                }
                length += 1;
            }
            // Only a strictly longer match replaces the result; a full match replaces the node.
            if length > self.matched {
                self.matched = length;
                self.position = at;
                if length == self.lookahead {
                    break;
                }
            }
        }
        self.parent[node] = self.parent[at];
        self.left[node] = self.left[at];
        self.right[node] = self.right[at];
        self.parent[self.left[at]] = node;
        self.parent[self.right[at]] = node;
        let parent = self.parent[at];
        if self.right[parent] == at {
            self.right[parent] = node;
        } else {
            self.left[parent] = node;
        }
        self.parent[at] = nil;
    }
    fn remove(&mut self, node: usize) {
        let nil = self.window;
        if self.parent[node] == nil {
            return;
        }
        let mut replacement;
        if self.right[node] == nil {
            replacement = self.left[node];
        } else if self.left[node] == nil {
            replacement = self.right[node];
        } else {
            replacement = self.left[node];
            if self.right[replacement] != nil {
                while self.right[replacement] != nil {
                    replacement = self.right[replacement];
                }
                self.right[self.parent[replacement]] = self.left[replacement];
                self.parent[self.left[replacement]] = self.parent[replacement];
                self.left[replacement] = self.left[node];
                self.parent[self.left[node]] = replacement;
            }
            self.right[replacement] = self.right[node];
            self.parent[self.right[node]] = replacement;
        }
        self.parent[replacement] = self.parent[node];
        let parent = self.parent[node];
        if self.right[parent] == node {
            self.right[parent] = replacement;
        } else {
            self.left[parent] = replacement;
        }
        self.parent[node] = nil;
    }
}

/// Walk the shared ring dictionary. References shorter than the format's minimum
/// are emitted as individual literals so the decoder advances by the same distance.
fn tokens(
    input: &[u8],
    window: usize,
    lookahead: usize,
    min_match: usize,
    mut emit: impl FnMut(usize, usize, u8),
) {
    let mut tree = Dictionary::new(window, lookahead);
    let (mut start, mut read) = (0, window - lookahead);
    let mut remaining = input.len().min(lookahead);
    tree.bytes[read..read + remaining].copy_from_slice(&input[..remaining]);
    if remaining == 0 {
        return;
    }
    let mut cursor = remaining;
    for i in 1..=lookahead {
        tree.insert(read - i);
    }
    tree.insert(read);
    while remaining > 0 {
        let matched = tree.matched.min(remaining);
        let count = if matched >= min_match { matched } else { 1 };
        emit(count, tree.position, tree.bytes[read]);
        for _ in 0..count {
            tree.remove(start);
            if let Some(&byte) = input.get(cursor) {
                cursor += 1;
                tree.bytes[start] = byte;
                if start < lookahead - 1 {
                    tree.bytes[start + window] = byte;
                }
            } else {
                remaining -= 1;
            }
            start = (start + 1) & (window - 1);
            read = (read + 1) & (window - 1);
            if remaining > 0 {
                tree.insert(read);
            }
        }
    }
}

/// Script and save streams interleave one low-bit-first literal flag byte with each group.
pub(crate) fn encode_tree(
    input: &[u8],
    window: usize,
    lookahead: usize,
    high: fn(usize) -> u8,
) -> Vec<u8> {
    let mut output = Vec::new();
    let mut group = vec![0];
    let mut mask = 1u8;
    tokens(input, window, lookahead, 2, |count, position, literal| {
        if count == 1 {
            group[0] |= mask;
            group.push(literal);
        } else {
            group.push(position as u8);
            group.push(high(position) | (count - 2) as u8);
        }
        mask = mask.wrapping_mul(2);
        if mask == 0 {
            output.extend_from_slice(&group);
            group.clear();
            group.push(0);
            mask = 1;
        }
    });
    if group.len() > 1 {
        output.extend(group);
    }
    output
}

/// PB2/PB3 split streams have high-bit-first reference flags and 11:5 little-endian pairs.
#[cfg(feature = "encode")]
pub(crate) fn encode_split(input: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut flags = Vec::new();
    let mut data = Vec::new();
    let mut bit = 0;
    tokens(input, 2048, 34, 3, |count, position, literal| {
        if bit == 0 {
            flags.push(0);
        }
        if count == 1 {
            data.push(literal);
        } else {
            *flags.last_mut().unwrap() |= 0x80 >> bit;
            data.extend((((position << 5) | (count - 3)) as u16).to_le_bytes());
        }
        bit = (bit + 1) % 8;
    });
    (flags, data)
}

/// Compresses `input` with the CSV2 LZSS scheme (2048-byte window, 33-byte lookahead, 11-bit position / 5-bit length).
///
/// Inverse of [`decode`]. Empty input produces an empty vector.
// CSV2 section encoder 0x140068210 (initial ring position 2015; original returns -1 on empty input).
pub fn encode(input: &[u8]) -> Vec<u8> {
    encode_tree(input, 2048, 33, |position| ((position >> 3) & 0xe0) as u8)
}
