// Copyright 2025 The Cloud Hypervisor Authors. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// natemu: the decoders are natemu's own, over other crates than upstream's; the trait is upstream's.

use std::result;

use flate2::{Decompress, DecompressError, FlushDecompress};
use thiserror::Error;
use zstd_safe::{DCtx, find_frame_compressed_size, get_error_name};

#[derive(Debug, Error)]
pub enum Error {
    #[error("zlib: {0}")]
    Zlib(#[from] DecompressError),
    #[error("zstd: {0}")]
    Zstd(&'static str),
}

pub(super) type Result<T> = result::Result<T, Error>;

/// Decoder for compressed clusters.
///
/// `input` may go on past the compressed data (an L2 entry gives its length in whole sectors), and
/// what follows is ignored. Returns how much of `output` was filled; nothing is written past it,
/// and no memory is allocated by a size the data claims.
pub trait Decoder: Send + Sync {
    fn decode(&self, input: &[u8], output: &mut [u8]) -> Result<usize>;
}

/// qcow2's "zlib" clusters: raw deflate, without zlib's header and checksum.
pub(super) struct ZlibDecoder;

impl Decoder for ZlibDecoder {
    fn decode(&self, input: &[u8], output: &mut [u8]) -> Result<usize> {
        let mut stream = Decompress::new(false);
        stream.decompress(input, output, FlushDecompress::Finish)?;
        Ok(stream.total_out() as usize)
    }
}

pub(super) struct ZstdDecoder;

impl Decoder for ZstdDecoder {
    /// Frame by frame (a cluster is one, but may be more) until `output` is full. Each is decoded in
    /// one call, straight into `output`: unlike zstd's streaming calls, that never allocates the
    /// window a frame's header asks for (up to 2 GiB), but it refuses bytes after the frame, so the
    /// frame's length is found first.
    fn decode(&self, mut input: &[u8], output: &mut [u8]) -> Result<usize> {
        let error = |code| Error::Zstd(get_error_name(code));
        let mut context = DCtx::try_create().ok_or(Error::Zstd("out of memory"))?;
        let mut filled = 0;
        while filled < output.len() && !input.is_empty() {
            let (frame, rest) = input.split_at(find_frame_compressed_size(input).map_err(error)?);
            filled += context
                .decompress(&mut output[filled..], frame)
                .map_err(error)?;
            input = rest;
        }
        Ok(filled)
    }
}
