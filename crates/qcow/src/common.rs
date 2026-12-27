// Copyright © 2021 Intel Corporation
//
// Copyright 2026 The Cloud Hypervisor Authors. All rights reserved.
//
// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// SPDX-License-Identifier: Apache-2.0 AND BSD-3-Clause

//! Shared helpers for QCOW2 read, write and deallocate paths.
//!
//! natemu: upstream's `cow_write_sync`, `scatter_read_sync` and `deallocate_range_result` took
//! `AsyncIoOperation` buffers and returned `AsyncIoError`/negative errnos. Here they take plain
//! slices and return `io::Result`; the logic is otherwise unchanged. The facade builds on them.

use std::cmp::min;
use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::decoder::Decoder;
use super::metadata::{BackingRead, ClusterReadMapping, DeallocAction, QcowMetadata};
use super::qcow_raw_file::QcowRawFile;
use super::util::COMPRESSED_SECTOR_SIZE;
use crate::file::ImageFile;

/// natemu: decompresses the cluster stored in the `size` bytes at `host_offset` into `out`, which is
/// a cluster long. Data that does not give exactly that many bytes is EIO, never a corrupt mark.
pub(super) fn decompress_cluster(
    file: &ImageFile,
    host_offset: u64,
    size: usize,
    out: &mut [u8],
    decoder: &dyn Decoder,
) -> io::Result<()> {
    let mut compressed = vec![0u8; size];
    let mut read = 0;
    while read < size {
        match file.read_at(&mut compressed[read..], host_offset + read as u64) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    // The size is rounded up to whole sectors, and the file may end with the data itself.
    if size - read >= COMPRESSED_SECTOR_SIZE as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    match decoder.decode(&compressed, out) {
        Ok(n) if n == out.len() => Ok(()),
        _ => Err(io::Error::from_raw_os_error(libc::EIO)),
    }
}

/// natemu: reads parts of an image's compressed clusters, and keeps the last few it decompressed for
/// one: small sequential reads then decompress each cluster once. An entry never goes stale: natemu
/// writes no compressed clusters, so no table entry names a host offset again once its cluster was
/// written to or freed.
pub(super) struct CompressedReader {
    decoder: Box<dyn Decoder>,
    cluster_size: usize,
    /// (host offset, decompressed cluster), the latest last.
    recent: Mutex<VecDeque<(u64, Vec<u8>)>>,
}

impl CompressedReader {
    /// Enough for a few readers side by side; at most 8 MiB an image (2 MiB clusters).
    const KEPT: usize = 4;

    pub(super) fn new(decoder: Box<dyn Decoder>, cluster_size: u64) -> Self {
        Self {
            decoder,
            cluster_size: cluster_size as usize,
            recent: Mutex::default(),
        }
    }

    /// Fills `out` with the bytes from `start` of the cluster stored in the `size` bytes at
    /// `host_offset`.
    pub(super) fn read(
        &self,
        file: &ImageFile,
        host_offset: u64,
        size: usize,
        start: usize,
        out: &mut [u8],
    ) -> io::Result<()> {
        if out.len() == self.cluster_size {
            return decompress_cluster(file, host_offset, size, out, &*self.decoder);
        }
        let part = start..start + out.len();
        let recent = || self.recent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, cluster)) = recent().iter().find(|(at, _)| *at == host_offset) {
            out.copy_from_slice(&cluster[part]);
            return Ok(());
        }
        let mut cluster = vec![0u8; self.cluster_size];
        decompress_cluster(file, host_offset, size, &mut cluster, &*self.decoder)?;
        out.copy_from_slice(&cluster[part]);
        let mut recent = recent();
        // Another thread may have kept it meanwhile: a second copy does no harm.
        if recent.len() == Self::KEPT {
            recent.pop_front();
        }
        recent.push_back((host_offset, cluster));
        Ok(())
    }
}

/// natemu: how long a disk may spend punching holes per [`PUNCH_WINDOW`]. Past it, freed clusters go to the
/// free list unpunched: their contents no longer matter (reads come from the tables, and a reused
/// cluster is written whole under the table lock), so only host space is reclaimed later. This
/// keeps a guest DISCARD or WRITE_ZEROES over many scattered clusters (32 ranges of 2 GiB in one
/// request) far inside the device's call limit (2 minutes).
const PUNCH_TIME: Duration = Duration::from_millis(250);
/// The window [`PUNCH_TIME`] applies to. A request (one call or the up to 32 calls of one DISCARD or
/// WRITE_ZEROES) longer than the window can punch `PUNCH_TIME` per window it spans, at most about 3 s
/// within the call limit, wherever its boundaries fall (the backend does not see them).
const PUNCH_WINDOW: Duration = Duration::from_secs(10);
/// The longest single punch, so one punch cannot hold a worker long.
const MAX_PUNCH: u64 = 128 << 20;

/// natemu: the punching time a disk has left in the current [`PUNCH_WINDOW`].
#[derive(Debug)]
pub(super) struct PunchBudget(Mutex<(Instant, Duration)>);

impl PunchBudget {
    pub(super) fn new() -> Self {
        Self(Mutex::new((Instant::now(), Duration::ZERO)))
    }

    fn available(&self) -> bool {
        let mut window = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if window.0.elapsed() >= PUNCH_WINDOW {
            *window = (Instant::now(), Duration::ZERO);
        }
        window.1 < PUNCH_TIME
    }

    fn spend(&self, time: Duration) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1 += time;
    }
}

/// Deallocates a byte range, returning the first error after applying
/// every action. natemu: contiguous punches are one call (upstream punched per cluster, about
/// 13 us each on APFS: 64 GiB of allocated clusters took about 14 s), with a time budget.
pub(super) fn deallocate_range(
    metadata: &QcowMetadata,
    data_file: &QcowRawFile,
    offset: u64,
    length: usize,
    sparse: bool,
    write_zeroes: bool,
    backing_file: Option<&dyn BackingRead>,
    budget: &PunchBudget,
) -> io::Result<()> {
    let actions = metadata.deallocate_bytes(
        offset,
        length,
        sparse,
        write_zeroes || backing_file.is_some(),
        backing_file,
    )?;
    let mut first_error = None;
    let mut i = 0;
    while i < actions.len() {
        match actions[i] {
            DeallocAction::PunchHole {
                host_offset,
                length,
            } => {
                let mut end = host_offset + length;
                let mut j = i + 1;
                while let Some(&DeallocAction::PunchHole {
                    host_offset: next,
                    length,
                }) = actions.get(j)
                    && next == end
                    && end + length - host_offset <= MAX_PUNCH.max(length)
                {
                    end += length;
                    j += 1;
                }
                let punched = if budget.available() {
                    let start = Instant::now();
                    let result = data_file.file().punch_hole(host_offset, end - host_offset);
                    budget.spend(start.elapsed());
                    result
                } else {
                    Ok(())
                };
                match punched {
                    // A failed punch keeps its clusters reserved (off both free lists).
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                    Ok(()) => {
                        metadata.complete_punch_holes(actions[i..j].iter().map(|a| match a {
                            DeallocAction::PunchHole { host_offset, .. } => *host_offset,
                            DeallocAction::WriteZeroes { .. } => unreachable!(),
                        }))
                    }
                }
                i = j;
            }
            DeallocAction::WriteZeroes {
                host_offset,
                length,
            } => {
                if let Err(e) = data_file.file().write_zeroes_at(host_offset, length) {
                    first_error.get_or_insert(e);
                }
                i += 1;
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Writes `data` to the data file cluster by cluster, allocating
/// and copying up backing data as needed. Writes are synchronous because
/// the host offset is only known after the metadata allocation.
pub(super) fn cow_write_at(
    address: u64,
    data: &[u8],
    metadata: &QcowMetadata,
    data_file: &QcowRawFile,
    backing_file: &Option<Arc<dyn BackingRead>>,
    cluster_size: u64,
) -> io::Result<()> {
    let total_len = data.len();
    let mut buf_offset = 0usize;

    while buf_offset < total_len {
        let curr_addr = address + buf_offset as u64;
        let intra_offset = curr_addr & (cluster_size - 1);
        let remaining_in_cluster = (cluster_size - intra_offset) as usize;
        let count = min(total_len - buf_offset, remaining_in_cluster);

        let chunk = &data[buf_offset..buf_offset + count];
        let whole = intra_offset == 0 && count == cluster_size as usize;
        // natemu: a whole-cluster write over a backing file passes its own data as the fill, so
        // a newly allocated cluster holds it (written under the table lock) before its L2 entry
        // exists. Upstream allocated it unwritten and wrote the data after the lock: a racing
        // read, or a crash in which a flush or eviction made that entry durable before the data,
        // then saw zeros, neither the old (backing) nor the new data.
        // natemu: a partial write reads the backing cluster (outside the lock) only when the
        // cluster turns out to need it as a fill; upstream read it for every partial write, even
        // into a cluster the overlay already held.
        let mut backing_data = None;
        let (host_offset, filled) = loop {
            let fill = match backing_file {
                Some(_) if whole => Some(chunk),
                _ => backing_data.as_deref(),
            };
            if let Some(mapped) =
                metadata.map_cluster_for_write(curr_addr, fill, backing_file.is_some())?
            {
                break mapped;
            }
            let cluster_begin = curr_addr - intra_offset;
            let mut data = vec![0u8; cluster_size as usize];
            backing_file.as_ref().unwrap().read_at(cluster_begin, &mut data)?;
            backing_data = Some(data);
        };
        if !(whole && filled) {
            data_file.file().write_all_at(chunk, host_offset)?;
        }
        buf_offset += count;
    }
    Ok(())
}

/// Reads cluster mappings synchronously into `out`, filling
/// holes, decompressing, and reading from the backing file as each
/// mapping requires.
pub(super) fn scatter_read(
    mappings: Vec<ClusterReadMapping>,
    out: &mut [u8],
    data_file: &QcowRawFile,
    backing_file: &Option<Arc<dyn BackingRead>>,
    compressed: &CompressedReader,
) -> io::Result<()> {
    let mut buf_offset = 0usize;
    for mapping in mappings {
        match mapping {
            ClusterReadMapping::Zero { length } => {
                out[buf_offset..buf_offset + length as usize].fill(0);
                buf_offset += length as usize;
            }
            ClusterReadMapping::Allocated {
                offset: host_offset,
                length,
            } => {
                let len = length as usize;
                data_file
                    .file()
                    .read_exact_at(&mut out[buf_offset..buf_offset + len], host_offset)?;
                buf_offset += len;
            }
            ClusterReadMapping::Compressed {
                host_offset,
                compressed_size,
                cluster_offset,
                length,
            } => {
                compressed.read(
                    data_file.file(),
                    host_offset,
                    compressed_size,
                    cluster_offset,
                    &mut out[buf_offset..buf_offset + length],
                )?;
                buf_offset += length;
            }
            ClusterReadMapping::Backing {
                offset: backing_offset,
                length,
            } => {
                backing_file.as_ref().unwrap().read_at(
                    backing_offset,
                    &mut out[buf_offset..buf_offset + length as usize],
                )?;
                buf_offset += length as usize;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::super::decoder::{Decoder, ZlibDecoder, ZstdDecoder};
    use super::super::metadata::ClusterReadMapping;
    use super::super::qcow_raw_file::QcowRawFile;
    use super::{CompressedReader, decompress_cluster, scatter_read};
    use crate::file::ImageFile;
    use crate::test_util::{TempFile, deflate, zstd};

    fn compressible(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i / 7 % 251) as u8).collect()
    }

    /// Decompresses the first `size` bytes of a file that holds `stored` into a cluster.
    fn decompress(
        stored: &[u8],
        size: usize,
        cluster_size: usize,
        decoder: &dyn Decoder,
    ) -> std::io::Result<Vec<u8>> {
        let tmp = TempFile::new().unwrap();
        tmp.as_file().write_all(stored).unwrap();
        let file = ImageFile::new(tmp.as_file().try_clone().unwrap());
        // One byte more, to see an over-long write.
        let mut out = vec![0x5a; cluster_size + 1];
        let result = decompress_cluster(&file, 0, size, &mut out[..cluster_size], decoder);
        assert_eq!(out.pop(), Some(0x5a));
        result.map(|()| out)
    }

    type Compress = fn(&[u8]) -> Vec<u8>;
    const TYPES: [(&dyn Decoder, Compress); 2] = [(&ZlibDecoder, deflate), (&ZstdDecoder, zstd)];

    #[test]
    fn compressed_clusters_of_every_size_ignore_what_follows_the_data() {
        for (decoder, compress) in TYPES {
            for bits in [9, 12, 16, 21] {
                let data = compressible(1 << bits);
                let mut stored = compress(&data);
                let exact = stored.len();
                assert_eq!(decompress(&stored, exact, 1 << bits, decoder).unwrap(), data);
                // The rest of the last sector: another cluster's data, or past the end of the file.
                let size = exact.next_multiple_of(512);
                assert_eq!(decompress(&stored, size, 1 << bits, decoder).unwrap(), data);
                stored.resize(size, 0xff);
                assert_eq!(decompress(&stored, size, 1 << bits, decoder).unwrap(), data);
            }
        }
    }

    #[test]
    fn damaged_compressed_clusters_are_errors() {
        const CLUSTER: usize = 65536;
        let data = compressible(CLUSTER);
        for (decoder, compress) in TYPES {
            let good = compress(&data);
            let eio = |stored: &[u8]| {
                let e = decompress(stored, stored.len(), CLUSTER, decoder).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(libc::EIO));
            };
            eio(&[0xff; 512]);
            eio(&[0; 512]);
            eio(&good[..good.len() / 2]);
            // Less than a cluster, alone and with a sector's padding.
            let mut short = compress(&data[1..]);
            eio(&short);
            short.resize(short.len().next_multiple_of(512), 0);
            eio(&short);
            // A file that ends a sector or more before the data does.
            let e = decompress(&good, good.len() + 512, CLUSTER, decoder).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
        }
        // More than a cluster: a zstd frame is whole or an error; of deflate data the first cluster
        // counts, as in QEMU.
        let long = compressible(CLUSTER + 1);
        let stored = zstd(&long);
        let e = decompress(&stored, stored.len(), CLUSTER, &ZstdDecoder).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO));
        let stored = deflate(&long);
        assert_eq!(
            decompress(&stored, stored.len(), CLUSTER, &ZlibDecoder).unwrap(),
            data
        );
    }

    #[test]
    fn a_zstd_cluster_may_be_several_frames() {
        let data = compressible(65536);
        let skippable = [0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3];
        let frames = [&zstd(&data[..1000])[..], &skippable, &zstd(&[]), &zstd(&data[1000..])];
        let mut stored = frames.concat();
        stored.resize(stored.len().next_multiple_of(512), 0);
        assert_eq!(
            decompress(&stored, stored.len(), 65536, &ZstdDecoder).unwrap(),
            data
        );
    }

    // Sizes a frame's header claims are never allocated. A 2 GiB window (zstd's streaming calls would
    // allocate it, or refuse the frame) does not matter; a content of 2^62 bytes is an error.
    #[test]
    fn a_zstd_frame_may_claim_any_size() {
        // Magic, descriptor (window, no content size), window 2^31, one raw last block of 512 bytes.
        let mut stored = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 21 << 3, 0x01, 0x10, 0x00];
        stored.extend([7; 512]);
        assert_eq!(
            decompress(&stored, stored.len(), 512, &ZstdDecoder).unwrap(),
            [7; 512]
        );
        // The same with an 8-byte content size and no window.
        let mut stored = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        stored.extend((1u64 << 62).to_le_bytes());
        stored.extend([0x01, 0x10, 0x00]);
        stored.extend([7; 512]);
        assert!(decompress(&stored, stored.len(), 512, &ZstdDecoder).is_err());
    }

    // Small reads decompress a cluster once; whole clusters are not kept.
    #[test]
    fn small_reads_of_a_compressed_cluster_decompress_it_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        struct Counting(Arc<AtomicUsize>);
        impl Decoder for Counting {
            fn decode(&self, i: &[u8], o: &mut [u8]) -> super::super::decoder::Result<usize> {
                self.0.fetch_add(1, SeqCst);
                ZstdDecoder.decode(i, o)
            }
        }
        const CLUSTER: usize = 65536;
        const SLOT: usize = 16384;
        let clusters: Vec<Vec<u8>> = (0..8u8)
            .map(|k| compressible(CLUSTER).iter().map(|b| b ^ k).collect())
            .collect();
        let tmp = TempFile::new().unwrap();
        for c in &clusters {
            let mut stored = zstd(c);
            assert!(stored.len() <= SLOT);
            stored.resize(SLOT, 0);
            tmp.as_file().write_all(&stored).unwrap();
        }
        let file = ImageFile::new(tmp.as_file().try_clone().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let reader = CompressedReader::new(Box::new(Counting(Arc::clone(&count))), CLUSTER as u64);
        let read = |k: usize, start: usize, len: usize| {
            let mut out = vec![0; len];
            reader
                .read(&file, (SLOT * k) as u64, SLOT, start, &mut out)
                .unwrap();
            assert!(out == clusters[k][start..start + len], "{k} {start}");
        };
        // Two readers side by side, each through four clusters.
        for k in 0..4 {
            for start in (0..CLUSTER).step_by(4096) {
                read(k, start, 4096);
                read(k + 4, start, 4096);
            }
        }
        assert_eq!(count.swap(0, SeqCst), 8);
        assert_eq!(reader.recent.lock().unwrap().len(), CompressedReader::KEPT);
        read(0, 0, CLUSTER);
        read(0, 0, CLUSTER);
        assert_eq!(count.load(SeqCst), 2);
    }

    #[test]
    fn single_full_mapping_short_read_errors() {
        // The mapping claims 200 bytes but the file holds only 100.
        let src: Vec<u8> = (0..100u8).collect();
        let tmp = TempFile::new().unwrap();
        tmp.as_file().write_all(&src).unwrap();
        tmp.as_file().sync_all().unwrap();

        let aligned = ImageFile::new(tmp.as_file().try_clone().unwrap());
        let data_file = QcowRawFile::from(aligned, 65536, 16).unwrap();

        let mut out = vec![0u8; 200];
        let mappings = vec![ClusterReadMapping::Allocated {
            offset: 0,
            length: 200,
        }];

        assert!(
            scatter_read(
                mappings,
                &mut out,
                &data_file,
                &None,
                &CompressedReader::new(Box::new(ZlibDecoder), 65536),
            )
            .is_err()
        );
    }

    #[test]
    fn single_full_mapping_reads() {
        let cluster = 65536usize;
        let src: Vec<u8> = (0..cluster).map(|i| (i % 251) as u8).collect();
        let tmp = TempFile::new().unwrap();
        tmp.as_file().write_all(&src).unwrap();
        tmp.as_file().sync_all().unwrap();

        let aligned = ImageFile::new(tmp.as_file().try_clone().unwrap());
        let data_file = QcowRawFile::from(aligned, cluster as u64, 16).unwrap();

        let mut out = vec![0u8; cluster];
        let mappings = vec![ClusterReadMapping::Allocated {
            offset: 0,
            length: cluster as u64,
        }];

        scatter_read(
            mappings,
            &mut out,
            &data_file,
            &None,
            &CompressedReader::new(Box::new(ZlibDecoder), cluster as u64),
        )
        .unwrap();
        assert_eq!(out, src);
    }
}
