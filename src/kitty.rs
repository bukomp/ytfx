//! Kitty graphics protocol output: frames are sent to the terminal as real pixel images
//! (scaled by the terminal into a cell rectangle) instead of half-block characters.
//! kitty itself gets frames through POSIX shared memory, so only a short escape sequence
//! goes through the tty; other terminals that speak the protocol get base64 inline data.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io::{self, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ratatui::layout::Rect;

use crate::graphics::Still;

const IMAGE_ID: u32 = 7331;
/// Still images get ids from here up, one per image on screen.
const STILL_IDS: u32 = 10_000;
/// Shared memory objects we created recently. kitty unlinks each one after reading it; we
/// unlink stragglers ourselves so a terminal that never reads them can't leak memory.
const SHM_KEEP: usize = 60;
const CHUNK: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    SharedMemory,
    Direct,
}

pub struct Kitty {
    transport: Transport,
    counter: u64,
    recent: VecDeque<CString>,
    shown: bool,
    /// Still images on screen (see `draw_stills`): (key, where) -> image id.
    stills: HashMap<(u64, Rect), u32>,
    /// Ids that may still be on screen after a clear: deleted before the next draw.
    stale: Vec<u32>,
    next_still: u32,
}

impl Kitty {
    /// Which terminals get the graphics renderer, based on the environment they set.
    pub fn detect() -> Option<Transport> {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        if std::env::var_os("TMUX").is_some() {
            return None; // tmux doesn't pass graphics through
        }
        if std::env::var_os("KITTY_WINDOW_ID").is_some() || var("TERM") == "xterm-kitty" {
            return Some(Transport::SharedMemory);
        }
        match var("TERM_PROGRAM").as_str() {
            "ghostty" | "WezTerm" => Some(Transport::Direct),
            _ => None,
        }
    }

    pub fn new(transport: Transport) -> Self {
        Kitty {
            transport,
            counter: 0,
            recent: VecDeque::new(),
            shown: false,
            stills: HashMap::new(),
            stale: Vec::new(),
            next_still: 0,
        }
    }

    /// Show an RGB24 frame stretched over `rect` (in cells), replacing the previous frame.
    pub fn draw(
        &mut self,
        out: &mut impl Write,
        rect: Rect,
        data: &[u8],
        w: usize,
        h: usize,
    ) -> io::Result<()> {
        self.clear_stills(out)?;
        self.send(out, IMAGE_ID, rect, data, w, h)?;
        self.shown = true;
        Ok(())
    }

    /// Show still images (`(key, rect, rgb, size)`, `key` unique per image), replacing
    /// the video and any other stills. An image already on screen at the same place is
    /// not sent again.
    pub fn draw_stills(&mut self, out: &mut impl Write, images: &[Still]) -> io::Result<()> {
        if self.shown {
            write!(out, "\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\")?;
            self.shown = false;
        }
        for id in self.stale.drain(..) {
            write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
        }
        let gone: Vec<(u64, Rect)> = self
            .stills
            .keys()
            .filter(|(key, rect)| !images.iter().any(|i| i.0 == *key && i.1 == *rect))
            .copied()
            .collect();
        for place in gone {
            if let Some(id) = self.stills.remove(&place) {
                write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
            }
        }
        for &(key, rect, data, (w, h)) in images {
            if self.stills.contains_key(&(key, rect)) {
                continue;
            }
            self.next_still = (self.next_still + 1) % 1_000_000;
            let id = STILL_IDS + self.next_still;
            self.send(out, id, rect, data, w, h)?;
            self.stills.insert((key, rect), id);
        }
        Ok(())
    }

    /// Transmit and place one image as `id`, replacing what that id showed.
    fn send(
        &mut self,
        out: &mut impl Write,
        id: u32,
        rect: Rect,
        data: &[u8],
        w: usize,
        h: usize,
    ) -> io::Result<()> {
        // z=-1 puts the image under text, so overlays drawn by ratatui stay readable.
        let ctrl = format!(
            "a=T,f=24,s={w},v={h},i={id},p=1,c={},r={},C=1,z=-1,q=2",
            rect.width, rect.height
        );
        write!(out, "\x1b[{};{}H", rect.y + 1, rect.x + 1)?;

        if self.transport == Transport::SharedMemory {
            match self.write_shm(&data[..w * h * 3]) {
                Ok(name) => {
                    let name = B64.encode(name.as_bytes());
                    write!(out, "\x1b_G{ctrl},t=s;{name}\x1b\\")?;
                    return Ok(());
                }
                // No usable shared memory: fall back to inline data for good.
                Err(_) => self.transport = Transport::Direct,
            }
        }

        let payload = B64.encode(&data[..w * h * 3]);
        let chunks: Vec<&[u8]> = payload.as_bytes().chunks(CHUNK).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            if i == 0 {
                write!(out, "\x1b_G{ctrl},t=d,m={more};")?;
            } else {
                write!(out, "\x1b_Gm={more};")?;
            }
            out.write_all(chunk)?;
            out.write_all(b"\x1b\\")?;
        }
        Ok(())
    }

    fn clear_stills(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.forget();
        for id in self.stale.drain(..) {
            write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
        }
        Ok(())
    }

    /// The screen was cleared, which may have removed the image: send it again next time.
    pub fn forget(&mut self) {
        self.stale.extend(self.stills.drain().map(|(_, id)| id));
    }

    /// Remove the image (leaving the player, opening an overlay).
    pub fn clear(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.clear_stills(out)?;
        if self.shown {
            write!(out, "\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\")?;
            self.shown = false;
        }
        Ok(())
    }

    fn write_shm(&mut self, data: &[u8]) -> io::Result<CString> {
        self.counter += 1;
        // macOS limits shm names to 31 bytes.
        let name = CString::new(format!("/ytfx{}.{}", std::process::id(), self.counter))?;
        // SAFETY: plain POSIX calls on a fresh object we own; the mapping is exactly
        // `data.len()` bytes and is unmapped before returning.
        unsafe {
            let fd = libc::shm_open(
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let fail = |fd| {
                let err = io::Error::last_os_error();
                libc::close(fd);
                libc::shm_unlink(name.as_ptr());
                err
            };
            if libc::ftruncate(fd, data.len() as libc::off_t) != 0 {
                return Err(fail(fd));
            }
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                data.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if ptr == libc::MAP_FAILED {
                return Err(fail(fd));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
            libc::munmap(ptr, data.len());
            libc::close(fd);
        }
        self.recent.push_back(name.clone());
        while self.recent.len() > SHM_KEEP {
            if let Some(old) = self.recent.pop_front() {
                // SAFETY: unlinking a name; ENOENT (kitty already did it) is fine.
                unsafe { libc::shm_unlink(old.as_ptr()) };
            }
        }
        Ok(name)
    }
}

impl Drop for Kitty {
    fn drop(&mut self) {
        for name in self.recent.drain(..) {
            // SAFETY: see write_shm.
            unsafe { libc::shm_unlink(name.as_ptr()) };
        }
    }
}
