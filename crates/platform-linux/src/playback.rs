//! Movies through the system's GStreamer (ADR 0013, ADR 0024).
//!
//! The library is opened on the first movie, so Albumen starts and runs without it. The
//! distribution supplies the codecs, as Windows does through Media Foundation. GStreamer
//! decodes, plays the sound and keeps both in time. This module only takes the pictures.

use std::ffi::{CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::{NonNull, null_mut};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libloading::Library;
use rustix::fs::{MemfdFlags, memfd_create};
use thiserror::Error;

/// Movies are shown in a window, so larger pictures would only cost time.
const MAX_EDGE: u32 = 1920;
/// The movies inside of photos last a few seconds.
const MAX_PART_BYTES: u64 = 256 << 20;
const MAX_FRAME_BYTES: usize = 256 << 20;
/// The first movie after an update of the system makes GStreamer look at all of its plugins.
const FIRST_FRAME_WITHIN: Duration = Duration::from_secs(20);

// Values from the headers of GStreamer 1.x. They are part of its stable C ABI.
const STATE_NULL: c_int = 1;
const STATE_PAUSED: c_int = 3;
const STATE_PLAYING: c_int = 4;
const STATE_CHANGE_FAILURE: c_int = 0;
const STATE_CHANGE_SUCCESS: c_int = 1;
const FORMAT_TIME: c_int = 3;
const SEEK_FLUSH_ACCURATE: c_int = 1 | 2;
const MESSAGE_EOS: c_int = 1;
const MESSAGE_ERROR: c_int = 1 << 1;

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackError {
    #[error("the movie cannot be read")]
    File,
    #[error("GStreamer or one of its plugins is missing")]
    Unavailable,
    #[error("the movie cannot be decoded")]
    Decode,
}

type Result<T> = std::result::Result<T, PlaybackError>;

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct Snapshot {
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub playing: bool,
    pub rate_rejected: Option<f64>,
    pub ended: bool,
    pub frame: Option<Frame>,
}

/// What a movie looks like before it is played.
#[derive(Debug)]
pub struct Poster {
    pub duration_ms: Option<u64>,
    pub frame: Frame,
}

/// Whether the system has GStreamer. The first call loads the library, but no plugins.
pub fn is_available() -> bool {
    api().is_some()
}

/// The first picture of a movie in its full size.
pub fn poster(path: &Path) -> Result<Poster> {
    // Nothing is heard while the library is being read.
    let mut player = Player::with(path, None, "video", None)?;
    player.set_state(STATE_PAUSED)?;
    loop {
        let snapshot = player.poll()?;
        if let Some(frame) = snapshot.frame {
            return Ok(Poster {
                duration_ms: snapshot.duration_ms,
                frame,
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A movie that is being played. It stops when this is dropped.
#[derive(Debug)]
pub struct Player {
    pipeline: Object,
    sink: Object,
    bus: Object,
    /// Keeps `/proc/self/fd/N` valid, which the pipeline reads from.
    _file: File,
    opened: Option<Instant>,
    /// Movies can only be sought once their first picture is there.
    seek_to: Option<u64>,
    // A flushing seek may briefly make the position unqueryable during release.
    last_position: Option<u64>,
    rate: f64,
    looping: bool,
    playing: bool,
    ended: bool,
    // Fields drop in order. Return the freed codec arenas only after the
    // last native reference and file descriptor have been released.
    _trim: Option<TrimPlayback>,
}

#[derive(Debug)]
struct TrimPlayback;

impl Drop for TrimPlayback {
    fn drop(&mut self) {
        crate::memory::return_unused();
    }
}

impl Player {
    /// Opens a movie, or the one in these bytes of a photo.
    pub fn open(path: &Path, part: Option<Range<u64>>) -> Result<Self> {
        Self::with(path, part, "audio+video+soft-volume", Some(MAX_EDGE))
    }

    fn with(
        path: &Path,
        part: Option<Range<u64>>,
        streams: &str,
        max_edge: Option<u32>,
    ) -> Result<Self> {
        if !path.is_absolute() {
            return Err(PlaybackError::File);
        }
        let api = api().ok_or(PlaybackError::Unavailable)?;
        if !api.is_ready() {
            return Err(PlaybackError::Unavailable);
        }
        let file = File::open(path).map_err(|_| PlaybackError::File)?;
        let file = match part {
            Some(part) => extract(file, part).map_err(|_| PlaybackError::File)?,
            None => file,
        };
        let limit = max_edge.map_or_else(String::new, |edge| {
            format!(
                "videoscale ! video/x-raw,width=[1,{edge}],height=[1,{edge}],pixel-aspect-ratio=1/1 ! "
            )
        });
        // Phones store how they were held.
        let pictures = api.parse_bin(&format!(
            "videoconvert ! videoflip video-direction=auto ! {limit}videoconvert ! \
             video/x-raw,format=RGBA ! appsink name=pictures max-buffers=1 drop=true"
        ))?;
        // By number, the path neither has to be escaped nor shows up in errors.
        let pipeline = api.parse(&format!(
            "playbin uri=file:///proc/self/fd/{} flags={streams}",
            file.as_raw_fd()
        ))?;
        // SAFETY: both are live objects. The property takes an element and keeps its own
        // reference, null ends the list of properties, and the two other calls return a new
        // reference or null.
        let (sink, bus) = unsafe {
            (api.object_set)(
                pipeline.ptr(),
                c"video-sink".as_ptr(),
                pictures.ptr(),
                null_mut::<c_void>(),
            );
            (
                (api.bin_get_by_name)(pictures.ptr(), c"pictures".as_ptr()),
                (api.element_get_bus)(pipeline.ptr()),
            )
        };
        Ok(Self {
            sink: Object::new(api, sink)?,
            bus: Object::new(api, bus)?,
            pipeline,
            _file: file,
            opened: Some(Instant::now()),
            seek_to: None,
            last_position: None,
            rate: 1.,
            looping: false,
            playing: false,
            ended: false,
            // Posters may be generated in bulk. Only trim for a viewer session.
            _trim: max_edge.map(|_| TrimPlayback),
        })
    }

    pub fn play(&mut self) -> Result<()> {
        if self.ended {
            self.seek(0)?;
        }
        // Time spent paused before the first picture is not decoding time.
        if !self.playing && self.opened.is_some() {
            self.opened = Some(Instant::now());
        }
        self.playing = true;
        self.set_state(STATE_PLAYING)
    }

    pub fn pause(&mut self) -> Result<()> {
        self.playing = false;
        self.set_state(STATE_PAUSED)
    }

    pub fn seek(&mut self, ms: u64) -> Result<()> {
        self.ended = false;
        self.seek_to = Some(ms);
        self.seek_if_ready();
        Ok(())
    }

    pub fn set_rate(&mut self, rate: f64) -> bool {
        let Some(ms) = self
            .time(self.pipeline.api.query_position)
            .or(self.last_position)
        else {
            return false;
        };
        if self.seek_at(ms, rate) {
            self.last_position = Some(ms);
            self.rate = rate;
            true
        } else {
            false
        }
    }

    // Seek to a time in nanoseconds with SET start and unchanged stop.
    // Keeping the rate on subsequent seeks also preserves it across loops.
    fn seek_at(&self, ms: u64, rate: f64) -> bool {
        let position = i64::try_from(ms.saturating_mul(1_000_000)).unwrap_or(i64::MAX);
        // SAFETY: a live pipeline and the documented GstSeekType values.
        unsafe {
            (self.pipeline.api.seek)(
                self.pipeline.ptr(),
                rate,
                FORMAT_TIME,
                SEEK_FLUSH_ACCURATE,
                1,
                position,
                0,
                -1,
            ) != 0
        }
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<()> {
        let volume = if volume.is_finite() { volume } else { 0. };
        self.set(c"volume", &format!("{:.3}", volume.clamp(0., 1.)))
    }

    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        self.set(c"mute", if muted { "true" } else { "false" })
    }

    pub fn set_looping(&mut self, looping: bool) -> Result<()> {
        self.looping = looping;
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Snapshot> {
        self.read_messages()?;
        self.seek_if_ready();
        let frame = self.next_frame()?;
        if frame.is_some() {
            self.opened = None;
        } else if self
            .opened
            .is_some_and(|opened| self.ended || opened.elapsed() > FIRST_FRAME_WITHIN)
        {
            return Err(PlaybackError::Decode);
        }
        let api = self.pipeline.api;
        self.last_position = self.time(api.query_position).or(self.last_position);
        Ok(Snapshot {
            position_ms: self.last_position.unwrap_or_default(),
            duration_ms: self.time(api.query_duration).filter(|&ms| ms > 0),
            playing: self.playing,
            rate_rejected: None,
            ended: self.ended,
            frame,
        })
    }

    fn read_messages(&mut self) -> Result<()> {
        let api = self.pipeline.api;
        loop {
            // SAFETY: the bus is live. The call returns a message that is ours, or null.
            let message = unsafe { (api.bus_pop)(self.bus.ptr(), MESSAGE_EOS | MESSAGE_ERROR) };
            let Some(message) = NonNull::new(message) else {
                return Ok(());
            };
            // SAFETY: a message starts with the fields of `Message`, and it is not used
            // after it was given back.
            let kind = unsafe {
                let kind = (*message.as_ptr()).kind;
                (api.mini_object_unref)(message.as_ptr().cast());
                kind
            };
            if kind == MESSAGE_ERROR {
                return Err(PlaybackError::Decode);
            }
            if self.looping {
                self.seek(0)?;
            } else if self.seek_to.is_none() {
                self.ended = true;
                self.playing = false;
            }
        }
    }

    fn seek_if_ready(&mut self) {
        let Some(ms) = self.seek_to else { return };
        let api = self.pipeline.api;
        // SAFETY: the pipeline is live, null results are allowed, and it does not wait.
        let is_done = unsafe {
            (api.element_get_state)(self.pipeline.ptr(), null_mut(), null_mut(), 0)
                == STATE_CHANGE_SUCCESS
        } && self.seek_at(ms, self.rate);
        if is_done {
            self.seek_to = None;
        }
    }

    fn time(&self, query: QueryTime) -> Option<u64> {
        let mut nanoseconds = 0;
        // SAFETY: the pipeline is live and the result is written to a local variable.
        let is_known = unsafe { query(self.pipeline.ptr(), FORMAT_TIME, &mut nanoseconds) } != 0;
        let nanoseconds = u64::try_from(nanoseconds).ok()?;
        is_known.then_some(nanoseconds / 1_000_000)
    }

    fn set(&self, property: &std::ffi::CStr, value: &str) -> Result<()> {
        let value = CString::new(value).map_err(|_| PlaybackError::Unavailable)?;
        // SAFETY: the pipeline is a live object with this property, and the text is copied.
        unsafe {
            (self.pipeline.api.set_property)(
                self.pipeline.ptr(),
                property.as_ptr(),
                value.as_ptr(),
            );
        }
        Ok(())
    }

    fn set_state(&self, state: c_int) -> Result<()> {
        // SAFETY: the pipeline is live and the state is one of the defined ones.
        let result = unsafe { (self.pipeline.api.element_set_state)(self.pipeline.ptr(), state) };
        if result == STATE_CHANGE_FAILURE {
            return Err(PlaybackError::Decode);
        }
        Ok(())
    }

    /// The picture that is due now, if it was not taken already. Does not wait.
    fn next_frame(&self) -> Result<Option<Frame>> {
        let api = self.pipeline.api;
        let take = |from: TakeSample| {
            // SAFETY: the sink is live. The sample is ours, or null.
            let sample = NonNull::new(unsafe { from(self.sink.ptr(), 0) })?;
            Some(Sample { api, sample })
        };
        // While paused, the picture at the current place is kept separately. Asking for the
        // next one forgets it, so it has to be taken first.
        let resting = take(api.pull_preroll);
        let Some(sample) = take(api.pull_sample).or(resting) else {
            return Ok(None);
        };
        sample.frame().map(Some).ok_or(PlaybackError::Decode)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Stop audio before decoder shutdown, including on navigation.
        let _ = self.set_muted(true);
        // Frees the decoder and the sound device. It must be done before the last reference
        // goes.
        let _ = self.set_state(STATE_NULL);
    }
}

/// Copies the movie out of a photo into memory. GStreamer has no source for a part of a file.
fn extract(mut photo: File, part: Range<u64>) -> io::Result<File> {
    let length = part.end.saturating_sub(part.start);
    if length == 0 || length > MAX_PART_BYTES || part.end > photo.metadata()?.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    photo.seek(SeekFrom::Start(part.start))?;
    let mut movie = File::from(memfd_create("albumen-clip", MemfdFlags::CLOEXEC)?);
    if io::copy(&mut photo.take(length), &mut movie)? != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(movie)
}

/// A reference to an object of GStreamer.
struct Object {
    api: &'static Api,
    object: NonNull<c_void>,
}

impl Object {
    /// Takes over the reference that a function has returned.
    fn new(api: &'static Api, object: *mut c_void) -> Result<Self> {
        let object = NonNull::new(object).ok_or(PlaybackError::Unavailable)?;
        Ok(Self { api, object })
    }

    fn ptr(&self) -> *mut c_void {
        self.object.as_ptr()
    }
}

impl std::fmt::Debug for Object {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Object")
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: this is the reference that `new` took over.
        unsafe { (self.api.object_unref)(self.ptr()) };
    }
}

struct Sample {
    api: &'static Api,
    sample: NonNull<c_void>,
}

impl Sample {
    fn frame(&self) -> Option<Frame> {
        let (width, height) = (self.length(c"width")?, self.length(c"height")?);
        let bytes = usize::try_from(u64::from(width) * u64::from(height) * 4).ok()?;
        if bytes > MAX_FRAME_BYTES {
            return None;
        }
        let mut rgba = vec![0; bytes];
        // SAFETY: the buffer belongs to the live sample, and at most `bytes` are written.
        // Rows of RGBA have no padding, because their length is a multiple of four.
        let copied = unsafe {
            let buffer = (self.api.sample_get_buffer)(self.sample.as_ptr());
            if buffer.is_null() {
                return None;
            }
            (self.api.buffer_extract)(buffer, 0, rgba.as_mut_ptr().cast(), bytes)
        };
        (copied == bytes).then_some(Frame {
            width,
            height,
            rgba,
        })
    }

    fn length(&self, name: &std::ffi::CStr) -> Option<u32> {
        let mut value = 0;
        // SAFETY: the caps and their structure belong to the live sample. Fixed caps, which
        // samples always have, contain exactly one structure.
        let is_known = unsafe {
            let caps = (self.api.sample_get_caps)(self.sample.as_ptr());
            if caps.is_null() {
                return None;
            }
            let structure = (self.api.caps_get_structure)(caps, 0);
            !structure.is_null()
                && (self.api.structure_get_int)(structure, name.as_ptr(), &mut value) != 0
        };
        u32::try_from(value)
            .ok()
            .filter(|&value| is_known && value > 0)
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        // SAFETY: the sample was given to us by the sink.
        unsafe { (self.api.mini_object_unref)(self.sample.as_ptr()) };
    }
}

/// The start of `GstMessage`: the public fields of `GstMiniObject`, then the kind.
#[repr(C)]
struct Message {
    gtype: usize,
    refcount: c_int,
    lockstate: c_int,
    flags: u32,
    functions: [*const c_void; 3],
    private_count: u32,
    private_data: *const c_void,
    kind: c_int,
}

type GetObject = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type Unref = unsafe extern "C" fn(*mut c_void);
type QueryTime = unsafe extern "C" fn(*mut c_void, c_int, *mut i64) -> c_int;
type TakeSample = unsafe extern "C" fn(*mut c_void, u64) -> *mut c_void;

/// Entry points resolved from the libraries, which stay loaded for the whole run.
struct Api {
    init_check: unsafe extern "C" fn(*mut c_int, *mut c_void, *mut *mut c_void) -> c_int,
    parse_launch: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> *mut c_void,
    parse_bin: unsafe extern "C" fn(*const c_char, c_int, *mut *mut c_void) -> *mut c_void,
    #[cfg(test)]
    object_get: unsafe extern "C" fn(*mut c_void, *const c_char, ...),
    object_set: unsafe extern "C" fn(*mut c_void, *const c_char, ...),
    object_ref_sink: GetObject,
    object_unref: Unref,
    mini_object_unref: Unref,
    set_property: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
    bin_get_by_name: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    element_get_bus: GetObject,
    element_set_state: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    element_get_state: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, u64) -> c_int,
    seek: unsafe extern "C" fn(*mut c_void, f64, c_int, c_int, c_int, i64, c_int, i64) -> c_int,
    query_position: QueryTime,
    query_duration: QueryTime,
    bus_pop: unsafe extern "C" fn(*mut c_void, c_int) -> *mut Message,
    sample_get_buffer: GetObject,
    sample_get_caps: GetObject,
    caps_get_structure: unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void,
    structure_get_int: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_int) -> c_int,
    buffer_extract: unsafe extern "C" fn(*mut c_void, usize, *mut c_void, usize) -> usize,
    pull_sample: TakeSample,
    pull_preroll: TakeSample,
    error_free: Unref,
    ready: OnceLock<bool>,
    _libraries: [Library; 4],
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref()
}

impl Api {
    fn load() -> Option<Self> {
        // SAFETY: loading runs the libraries' constructors. They are the system's own copies,
        // found on the default search path, and have no preconditions.
        let open = |name: &str| unsafe { Library::new(name) }.ok();
        let glib = open("libglib-2.0.so.0")?;
        let gobject = open("libgobject-2.0.so.0")?;
        let core = open("libgstreamer-1.0.so.0")?;
        let app = open("libgstapp-1.0.so.0")?;
        /// Copies a function pointer out of a library.
        macro_rules! symbol {
            ($library:ident, $name:literal) => {
                // SAFETY: the field type repeats the declaration in the headers, and
                // `_libraries` keeps the code mapped for as long as the pointer exists.
                *unsafe { $library.get($name) }.ok()?
            };
        }
        Some(Self {
            init_check: symbol!(core, b"gst_init_check\0"),
            parse_launch: symbol!(core, b"gst_parse_launch\0"),
            parse_bin: symbol!(core, b"gst_parse_bin_from_description\0"),
            #[cfg(test)]
            object_get: symbol!(gobject, b"g_object_get\0"),
            object_set: symbol!(gobject, b"g_object_set\0"),
            object_ref_sink: symbol!(core, b"gst_object_ref_sink\0"),
            object_unref: symbol!(core, b"gst_object_unref\0"),
            mini_object_unref: symbol!(core, b"gst_mini_object_unref\0"),
            set_property: symbol!(core, b"gst_util_set_object_arg\0"),
            bin_get_by_name: symbol!(core, b"gst_bin_get_by_name\0"),
            element_get_bus: symbol!(core, b"gst_element_get_bus\0"),
            element_set_state: symbol!(core, b"gst_element_set_state\0"),
            element_get_state: symbol!(core, b"gst_element_get_state\0"),
            seek: symbol!(core, b"gst_element_seek\0"),
            query_position: symbol!(core, b"gst_element_query_position\0"),
            query_duration: symbol!(core, b"gst_element_query_duration\0"),
            bus_pop: symbol!(core, b"gst_bus_pop_filtered\0"),
            sample_get_buffer: symbol!(core, b"gst_sample_get_buffer\0"),
            sample_get_caps: symbol!(core, b"gst_sample_get_caps\0"),
            caps_get_structure: symbol!(core, b"gst_caps_get_structure\0"),
            structure_get_int: symbol!(core, b"gst_structure_get_int\0"),
            buffer_extract: symbol!(core, b"gst_buffer_extract\0"),
            pull_sample: symbol!(app, b"gst_app_sink_try_pull_sample\0"),
            pull_preroll: symbol!(app, b"gst_app_sink_try_pull_preroll\0"),
            error_free: symbol!(glib, b"g_error_free\0"),
            ready: OnceLock::new(),
            _libraries: [glib, gobject, core, app],
        })
    }

    /// Finds the plugins. After an update of the system this can take seconds.
    fn is_ready(&self) -> bool {
        *self.ready.get_or_init(|| {
            // SAFETY: null stands for a program without arguments and for no error report.
            unsafe { (self.init_check)(null_mut(), null_mut(), null_mut()) != 0 }
        })
    }

    /// Builds a pipeline.
    fn parse(&'static self, description: &str) -> Result<Object> {
        self.build(description, |text, error| {
            // SAFETY: the text ends with a zero byte, and the error goes to a variable.
            unsafe { (self.parse_launch)(text, error) }
        })
    }

    /// Builds a part of a pipeline that is connected where it has an open end.
    fn parse_bin(&'static self, description: &str) -> Result<Object> {
        self.build(description, |text, error| {
            // SAFETY: as above.
            unsafe { (self.parse_bin)(text, 1, error) }
        })
    }

    fn build(
        &'static self,
        description: &str,
        parse: impl Fn(*const c_char, *mut *mut c_void) -> *mut c_void,
    ) -> Result<Object> {
        let description = CString::new(description).map_err(|_| PlaybackError::Unavailable)?;
        let mut error = null_mut();
        let object = parse(description.as_ptr(), &mut error);
        if !object.is_null() {
            // SAFETY: a new object belongs to nobody yet. This makes its reference ours.
            unsafe { (self.object_ref_sink)(object) };
        }
        let object = Object::new(self, object);
        if !error.is_null() {
            // Without one of the elements there is an error and an incomplete object.
            // SAFETY: the function above has created the error.
            unsafe { (self.error_free)(error) };
            return Err(PlaybackError::Unavailable);
        }
        object
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two seconds of 320x180 pixels with sound, at `offset` of a file.
    fn movie(dir: &Path, offset: usize) -> std::path::PathBuf {
        let api = api().expect("GStreamer");
        assert!(api.is_ready());
        let path = dir.join("movie #1 ü.mov");
        let raw = dir.join("raw.mov");
        let pipeline = api
            .parse(&format!(
                "videotestsrc num-buffers=60 ! video/x-raw,width=320,height=180,framerate=30/1 ! \
                 jpegenc ! qtmux name=mux ! filesink location={} \
                 audiotestsrc num-buffers=86 ! audio/x-raw,rate=44100 ! audioconvert ! mux.",
                raw.display()
            ))
            .expect("encoder");
        // SAFETY: the pipeline is live, and it is stopped before it is freed.
        unsafe {
            (api.element_set_state)(pipeline.ptr(), STATE_PLAYING);
            let bus = Object::new(api, (api.element_get_bus)(pipeline.ptr())).unwrap();
            let start = Instant::now();
            loop {
                if let Some(message) =
                    NonNull::new((api.bus_pop)(bus.ptr(), MESSAGE_EOS | MESSAGE_ERROR))
                {
                    assert_eq!((*message.as_ptr()).kind, MESSAGE_EOS);
                    (api.mini_object_unref)(message.as_ptr().cast());
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(30));
                std::thread::sleep(Duration::from_millis(5));
            }
            (api.element_set_state)(pipeline.ptr(), STATE_NULL);
        }
        let mut bytes = vec![7; offset];
        File::open(raw).unwrap().read_to_end(&mut bytes).unwrap();
        if offset > 0 {
            bytes.extend([9; 100]);
        }
        std::io::Write::write_all(&mut File::create(&path).unwrap(), &bytes).unwrap();
        path
    }

    fn wait(player: &mut Player, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let start = Instant::now();
        loop {
            let snapshot = player.poll().expect("poll");
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{snapshot:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "needs GStreamer with its base and good plugins"]
    fn active_drop_mutes_and_stops_the_native_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let mut player = Player::open(&movie(dir.path(), 0), None).unwrap();
        player.set_muted(false).unwrap();
        player.set_volume(0.35).unwrap();
        player.play().unwrap();
        wait(&mut player, |s| s.playing && s.position_ms > 100);

        let api = player.pipeline.api;
        // SAFETY: build() already sank this pipeline. ref_sink adds an
        // ordinary reference so we can inspect it after dropping the player.
        let retained = unsafe { (api.object_ref_sink)(player.pipeline.ptr()) };
        let pipeline = Object::new(api, retained).unwrap();
        let audio = || {
            let mut mute: c_int = 0;
            let mut volume = 0_f64;
            // SAFETY: playbin exposes mute as gboolean and volume as gdouble.
            // Both outputs are live until the null-terminated call returns.
            unsafe {
                (api.object_get)(
                    pipeline.ptr(),
                    c"mute".as_ptr(),
                    &raw mut mute,
                    c"volume".as_ptr(),
                    &raw mut volume,
                    null_mut::<c_void>(),
                );
            }
            (mute, volume)
        };
        let (mute, volume) = audio();
        assert_eq!(mute, 0);
        assert!((volume - 0.35).abs() < 0.001);
        drop(player);
        assert_ne!(audio().0, 0);
        let mut state = 0;
        // SAFETY: pipeline is retained and the state output is initialized.
        let result =
            unsafe { (api.element_get_state)(pipeline.ptr(), &raw mut state, null_mut(), 0) };
        assert_eq!((result, state), (STATE_CHANGE_SUCCESS, STATE_NULL));
    }

    #[test]
    #[ignore = "needs GStreamer, H.264 and H.265 plugins, and ALBUMEN_SYNTHETIC"]
    fn gstreamer_decodes_h264_and_h265() {
        let dir = std::path::PathBuf::from(
            std::env::var_os("ALBUMEN_SYNTHETIC").expect("video fixtures"),
        );
        for name in ["h264.mp4", "h265.mp4"] {
            let path = dir.join(name);
            let mut player = Player::open(&path, None).expect("open codec fixture");
            player.set_muted(true).unwrap();
            player.play().unwrap();
            let frame = wait(&mut player, |state| state.frame.is_some())
                .frame
                .unwrap();
            assert_eq!((frame.width, frame.height), (320, 180));
            assert!(
                frame
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] > 160 && p[1] < 90)
            );
            wait(&mut player, |state| state.position_ms > 200);
        }
    }
    #[test]
    #[ignore = "needs GStreamer with its base and good plugins"]
    fn gstreamer_plays_files_and_parts_of_them() {
        let dir = tempfile::tempdir().unwrap();
        for offset in [0, 5000] {
            let path = movie(dir.path(), offset);
            let end = path.metadata().unwrap().len() - 100;
            let part = (offset > 0).then_some(offset as u64..end);
            let mut player = Player::open(&path, part).expect("open");
            player.set_muted(true).unwrap();
            player.set_volume(0.5).unwrap();
            player.play().unwrap();
            let first = wait(&mut player, |state| state.frame.is_some());
            let frame = first.frame.unwrap();
            assert_eq!((frame.width, frame.height), (320, 180));
            assert_eq!(frame.rgba.len(), 320 * 180 * 4);
            // The first bar of the test picture is white.
            assert!(frame.rgba[..4].iter().all(|&byte| byte > 180));
            let moving = wait(&mut player, |state| state.position_ms > 200);
            assert!(
                moving
                    .duration_ms
                    .is_some_and(|ms| (1950..2100).contains(&ms))
            );

            player.pause().unwrap();
            for speed in [0.5, 0.75, 1., 1.25, 1.5, 2., 3., 1.25, 1.] {
                assert!(player.set_rate(speed), "seekable fixture at {speed}×");
                assert!(!player.poll().unwrap().playing);
            }
            player.seek(1500).unwrap();
            wait(&mut player, |state| state.frame.is_some());
            let there = wait(&mut player, |state| state.position_ms >= 1450);
            assert!(!there.playing && there.position_ms <= 1550);

            player.play().unwrap();
            let end = wait(&mut player, |state| state.ended);
            assert!(!end.playing);
            player.play().unwrap();
            wait(&mut player, |state| {
                !state.ended && state.position_ms < 1000
            });

            player.set_looping(true).unwrap();
            player.seek(1800).unwrap();
            wait(&mut player, |state| state.position_ms > 1800);
            let again = wait(&mut player, |state| state.position_ms < 1000);
            assert!(again.playing && !again.ended);
        }
    }

    #[test]
    #[ignore = "needs GStreamer with its base and good plugins"]
    fn gstreamer_reads_posters_and_refuses_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let poster = poster(&movie(dir.path(), 0)).expect("poster");
        assert_eq!((poster.frame.width, poster.frame.height), (320, 180));
        assert!(poster.duration_ms.is_some_and(|ms| ms >= 1950));

        let broken = dir.path().join("broken.mov");
        std::io::Write::write_all(&mut File::create(&broken).unwrap(), &[1; 5000]).unwrap();
        assert_eq!(super::poster(&broken).unwrap_err(), PlaybackError::Decode);
        assert!(Player::open(Path::new("movie.mov"), None).is_err());
    }
}
