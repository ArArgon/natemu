//! `debug.io.audio_wav`: the guest's output as a 48 kHz, 16-bit stereo WAV file. The stream engine hands frames over
//! ([`Wav::push`]); a writer thread of its own puts them in the file and makes no file call with the queue's lock held,
//! so file I/O never delays a stream tick (the tick only queues, under that lock). Time while
//! no stream runs is written as silence, counted from V since the first stream start ([`Wav::start`]), so the bursts of
//! a test keep their places in the file. The sink belongs to the process: a machine that starts again (`machine.on_reset
//! = "restart"`) gets the same one ([`Wav::open`]) and the file goes on. The header's sizes are rewritten after each
//! write, so the file is a valid WAV at any moment; the format's 4 GiB limit (about 6 hours) ends the writing.
use std::collections::VecDeque;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub const RATE: u64 = 48_000;
pub const FRAME: u64 = 4;
const HEADER: u64 = 44;

enum Chunk {
    Bytes(Vec<u8>),
    Silence(u64),
}

#[derive(Default)]
struct Buf {
    pending: VecDeque<Chunk>,
    /// Frames handed over (pending or written).
    frames: u64,
    /// Frames in the file.
    written: u64,
    /// V of the first stream start: silence is counted from it.
    origin: Option<u64>,
    /// The writer's error, if a write failed (later frames are dropped, not queued).
    error: Option<String>,
}

pub struct Wav {
    path: PathBuf,
    buf: Mutex<Buf>,
    /// Rung when frames are pending (the writer waits on it) and when a write finished (`flush` waits on it).
    changed: Condvar,
}

fn lock(m: &Mutex<Buf>) -> MutexGuard<'_, Buf> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn header(data: u64) -> [u8; HEADER as usize] {
    let data = data.min(u64::from(u32::MAX) - 36) as u32;
    let mut h = [0u8; HEADER as usize];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&2u16.to_le_bytes());
    h[24..28].copy_from_slice(&(RATE as u32).to_le_bytes());
    h[28..32].copy_from_slice(&((RATE * FRAME) as u32).to_le_bytes());
    h[32..34].copy_from_slice(&(FRAME as u16).to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

impl Wav {
    /// The process's sink for `path`: the one opened before (a restarted machine's), or a new one, the file created or
    /// emptied, with its writer thread.
    pub fn open(path: &Path) -> crate::Result<Arc<Wav>> {
        static SINKS: Mutex<Vec<Arc<Wav>>> = Mutex::new(Vec::new());
        let mut sinks = SINKS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = sinks.iter().find(|w| w.path == path) {
            return Ok(w.clone());
        }
        let mut file = std::fs::File::create(path).map_err(|e| format!("debug.io.audio_wav: {}: {e}", path.display()))?;
        file.write_all(&header(0)).map_err(|e| format!("debug.io.audio_wav: {}: {e}", path.display()))?;
        let w = Arc::new(Wav { path: path.to_path_buf(), buf: Mutex::default(), changed: Condvar::new() });
        let me = w.clone();
        std::thread::Builder::new()
            .name("hda-wav".into())
            .spawn(move || me.write_loop(file))
            .map_err(|e| format!("debug.io.audio_wav: writer thread: {e}"))?;
        sinks.push(w.clone());
        Ok(w)
    }
    /// A stream starts at V = `v0`: the silence since the last frame handed over (counted from the first start).
    pub fn start(&self, v0: u64, frequency: u64) {
        let mut b = lock(&self.buf);
        if b.error.is_some() {
            return;
        }
        let origin = *b.origin.get_or_insert(v0);
        let due = natemu_abi::clock::scale(v0.saturating_sub(origin), RATE, frequency);
        if due > b.frames {
            let n = due - b.frames;
            b.frames = due;
            b.pending.push_back(Chunk::Silence(n));
            self.changed.notify_all();
        }
    }
    /// Whole frames (s16le L, R) to append.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut b = lock(&self.buf);
        if b.error.is_some() {
            return;
        }
        b.frames += bytes.len() as u64 / FRAME;
        b.pending.push_back(Chunk::Bytes(bytes.to_vec()));
        self.changed.notify_all();
    }
    /// Waits until every frame handed over is in the file (a run's end).
    pub fn flush(&self) {
        let mut b = lock(&self.buf);
        while (!b.pending.is_empty() || b.written < b.frames) && b.error.is_none() {
            b = self.changed.wait(b).unwrap_or_else(|e| e.into_inner());
        }
    }
    fn write_loop(&self, mut file: std::fs::File) {
        let zeros = vec![0u8; 64 * 1024];
        // Frames in the file: the writer's own count (`Buf::written` mirrors it for `flush`).
        let mut written = 0u64;
        loop {
            let chunk = {
                let mut b = lock(&self.buf);
                loop {
                    if let Some(c) = b.pending.pop_front() {
                        break c;
                    }
                    b = self.changed.wait(b).unwrap_or_else(|e| e.into_inner());
                }
            };
            let (frames, result) = match &chunk {
                Chunk::Bytes(v) => (v.len() as u64 / FRAME, file.write_all(v)),
                Chunk::Silence(n) => {
                    let mut left = n * FRAME;
                    let mut r = Ok(());
                    while left > 0 && r.is_ok() {
                        let take = left.min(zeros.len() as u64) as usize;
                        r = file.write_all(&zeros[..take]);
                        left -= take as u64;
                    }
                    (*n, r)
                }
            };
            written += frames;
            let data = written * FRAME;
            // The header, outside the lock.
            let result = result.and_then(|()| {
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&header(data))?;
                file.seek(SeekFrom::End(0)).map(drop)
            });
            let result = result.and_then(|()| {
                if data + HEADER > u64::from(u32::MAX) {
                    Err(std::io::Error::other("the WAV format's 4 GiB limit"))
                } else {
                    Ok(())
                }
            });
            if let Err(e) = &result {
                eprintln!("natemu: debug.io.audio_wav: {}: {e}; no more frames are written", self.path.display());
            }
            let mut b = lock(&self.buf);
            b.written = written;
            if let Err(e) = result {
                b.error = Some(e.to_string());
                b.pending.clear();
                self.changed.notify_all();
                return;
            }
            self.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames and silence land in order, the silence counted from the first start; the header's sizes follow; a second
    /// open of the same path is the same sink.
    #[test]
    fn frames_and_silence_are_written_in_order() {
        let dir = std::env::temp_dir().join(format!("natemu-hda-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.wav");
        let w = Wav::open(&path).unwrap();
        assert!(Arc::ptr_eq(&w, &Wav::open(&path).unwrap()));
        let f = 24_000_000;
        w.start(1000, f);
        w.push(&[1, 0, 2, 0, 3, 0, 4, 0]);
        // 1 ms after the first start: 48 frames from the origin, 2 already there.
        w.start(1000 + f / 1000, f);
        w.push(&[9, 0, 9, 0]);
        w.flush();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        assert_eq!(data, 49 * 4);
        assert_eq!(bytes.len() as u32, 44 + data);
        assert_eq!(&bytes[44..52], &[1, 0, 2, 0, 3, 0, 4, 0]);
        assert!(bytes[52..44 + 48 * 4].iter().all(|&b| b == 0));
        assert_eq!(&bytes[44 + 48 * 4..], &[9, 0, 9, 0]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
