use std::ffi::{c_char, c_int, c_long, c_void, CStr};
use std::ptr::NonNull;

enum MusicEmu {}

unsafe extern "C" {
    fn gme_open_data(
        data: *const c_void,
        size: c_long,
        out: *mut *mut MusicEmu,
        rate: c_int,
    ) -> *const c_char;
    fn gme_start_track(emu: *mut MusicEmu, index: c_int) -> *const c_char;
    fn gme_play(emu: *mut MusicEmu, count: c_int, out: *mut i16) -> *const c_char;
    fn gme_track_count(emu: *const MusicEmu) -> c_int;
    fn gme_seek(emu: *mut MusicEmu, msec: c_int) -> *const c_char;
    fn gme_set_autoload_playback_limit(emu: *mut MusicEmu, enabled: c_int);
    fn gme_delete(emu: *mut MusicEmu);
}

/// The same native Game Music Emu library linked by Songwalker's chip module.
pub struct Chip {
    emu: NonNull<MusicEmu>,
    _source: Vec<u8>,
}

impl Chip {
    pub fn open(bytes: Vec<u8>, subsong: i32, rate: u32, position: u64) -> Result<Self, String> {
        let mut emu = std::ptr::null_mut();
        check(unsafe {
            gme_open_data(
                bytes.as_ptr().cast(),
                bytes.len() as c_long,
                &mut emu,
                rate as c_int,
            )
        })?;
        let emu = NonNull::new(emu).ok_or("missing chip decoder")?;
        let source = Self {
            emu,
            _source: bytes,
        };
        if subsong < 0 || subsong >= unsafe { gme_track_count(emu.as_ptr()) } {
            return Err("invalid chip subsong".into());
        }
        unsafe { gme_set_autoload_playback_limit(emu.as_ptr(), 0) };
        check(unsafe { gme_start_track(emu.as_ptr(), subsong) })?;
        if position != 0 {
            check(unsafe { gme_seek(emu.as_ptr(), position as c_int) })?;
        }
        Ok(source)
    }

    pub fn fill(&mut self, pcm: &mut [i16]) -> Result<(), String> {
        check(unsafe { gme_play(self.emu.as_ptr(), pcm.len() as c_int, pcm.as_mut_ptr()) })
    }
}

impl Drop for Chip {
    fn drop(&mut self) {
        unsafe { gme_delete(self.emu.as_ptr()) }
    }
}

fn check(error: *const c_char) -> Result<(), String> {
    if error.is_null() {
        Ok(())
    } else {
        Err(unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned())
    }
}
