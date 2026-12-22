//! Recognition in processes of its own. Vision takes one request at a time in a process,
//! whatever threads ask, while several processes read as many pages at once: a [`Reader`] is a
//! copy of this program that recognizes the bitmaps piped to it. It also outlives Vision, whose
//! text recognizer can wait forever for the Neural Engine: a reader that has stopped ends
//! itself, and another reads the page.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{Bitmap, Line, OcrError, OcrOptions, PixelFormat, Point, Quad, Word, recognize};

/// The argument that makes this program a reader; the seconds of its patience follow it.
const READER: &str = "__ocr-reader";
/// What a reader writes first, so another program started in its place is not taken for one.
const GREETING: &[u8; 8] = b"goat-ocr";
/// Whether an answer holds lines or an error's text.
const LINES: u8 = 0;
const FAILED: u8 = 1;
/// How often a reader looks whether it is getting anywhere, and the processor time a look must
/// find spent.
const LOOK: Duration = Duration::from_secs(5);
const ALIVE: Duration = Duration::from_millis(5);
/// How long each process tried on one page may do nothing, no model being compiled for it,
/// before it ends itself. A stalled recognizer never starts again; one kept waiting by a
/// machine short of memory does.
const PATIENCE: [Duration; 3] = [
    Duration::from_mins(1),
    Duration::from_mins(5),
    Duration::from_mins(30),
];

/// Serves as a reader until the pipe closes when `args`, without the program name, ask for one;
/// whether they did. Every program that starts a [`Reader`] calls this before anything else.
pub fn serve(args: &[OsString]) -> bool {
    let [reader, patience] = args else {
        return false;
    };
    let patience = patience.to_str().and_then(|text| text.parse().ok());
    let (true, Some(patience)) = (reader == READER, patience) else {
        return false;
    };
    thread::spawn(move || watch(Duration::from_secs(patience)));
    // A broken pipe is how a reader learns its work is over.
    let _ = answer(&mut io::stdin().lock(), &mut io::stdout().lock());
    true
}

/// Whether a page is being recognized.
static READING: AtomicBool = AtomicBool::new(false);

/// Ends this process once a recognition has done nothing for `patience`.
fn watch(patience: Duration) {
    let (mut spent, mut still) = (processor_time(), Duration::ZERO);
    while still < patience {
        thread::sleep(LOOK);
        let now = processor_time();
        let moved =
            !READING.load(Ordering::Relaxed) || now.saturating_sub(spent) >= ALIVE || compiling();
        still = if moved { Duration::ZERO } else { still + LOOK };
        spent = now;
    }
    std::process::exit(1);
}

/// The processor time this process has used.
fn processor_time() -> Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes a whole `rusage` to the pointer, which is valid for one, and
    // one of zeros is valid too, should it fail.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let time = |time: libc::timeval| {
        Duration::from_secs(time.tv_sec.unsigned_abs())
            + Duration::from_micros(u64::from(time.tv_usec.unsigned_abs()))
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

fn answer(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    to.write_all(GREETING)?;
    to.flush()?;
    loop {
        let (width, height) = (read_u32(from)?, read_u32(from)?);
        let mut data = vec![0; width as usize * height as usize];
        from.read_exact(&mut data)?;
        let bitmap = Bitmap {
            width,
            height,
            stride: width as usize,
            format: PixelFormat::Gray8,
            data: &data,
        };
        READING.store(true, Ordering::Relaxed);
        let read = recognize(&bitmap, &OcrOptions::default());
        READING.store(false, Ordering::Relaxed);
        match read {
            Ok(lines) => {
                to.write_all(&[LINES])?;
                write_lines(to, &lines)?;
            }
            Err(error) => {
                to.write_all(&[FAILED])?;
                write_text(to, &error.to_string())?;
            }
        }
        to.flush()?;
    }
}

/// Recognizes gray pages one after another.
#[derive(Debug, Default)]
pub enum Reader {
    /// Waits for a first page to start a process for.
    #[default]
    Idle,
    Started(Child),
    /// Reads in this process, a copy of it having failed to start.
    Here,
}

impl Reader {
    /// The lines of the page `data`, `width` by `height` gray bytes, as [`recognize`] reads
    /// them with the default options.
    pub fn read(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<Line>, OcrError> {
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        let turn = Turn::take();
        let lines = self.read_page(width, height, data)?;
        turn.end(&lines);
        Ok(lines)
    }

    fn read_page(&mut self, width: u32, height: u32, data: &[u8]) -> Result<Vec<Line>, OcrError> {
        for patience in PATIENCE {
            if matches!(self, Reader::Idle) {
                *self = start(patience).map_or(Reader::Here, Reader::Started);
            }
            let Reader::Started(child) = self else {
                let bitmap = Bitmap {
                    width,
                    height,
                    stride: width as usize,
                    format: PixelFormat::Gray8,
                    data,
                };
                return recognize(&bitmap, &OcrOptions::default());
            };
            match ask(child, width, height, data) {
                Ok(answer) => return answer.map_err(OcrError::Vision),
                Err(_) => *self = Reader::Idle,
            }
        }
        Err(OcrError::Vision(format!(
            "the text recognizer stopped {} times without reading the page",
            PATIENCE.len()
        )))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Reader::Started(child) = self {
            // Its input closes with it; what it was still reading is not wanted.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn start(patience: Duration) -> io::Result<Child> {
    /// One process starts at a time. macOS cannot make a pipe closed to other processes from
    /// the first: one started just then would hold this one's open, which would then never
    /// learn that its work is over.
    static STARTING: Mutex<()> = Mutex::new(());
    let starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut child = Command::new(std::env::current_exe()?)
        .arg(READER)
        .arg(patience.as_secs().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    drop(starting);
    let mut greeting = [0; GREETING.len()];
    let greeted = match &mut child.stdout {
        Some(from) => from.read_exact(&mut greeting),
        None => Err(io::ErrorKind::BrokenPipe.into()),
    };
    if greeted.is_err() || greeting != *GREETING {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(child)
}

/// Set once the models pages need are compiled.
static SETTLED: AtomicBool = AtomicBool::new(false);
/// Held by the page being read until then; whether it is known that they may not be.
static TURN: Mutex<bool> = Mutex::new(false);

/// A page's turn to be read. The first time a program recognizes text, macOS compiles five
/// models as pages come to need them, for a minute or more each on a busy machine, and once
/// for every process that asks. Until a page with text needs no new one, pages go one by one.
struct Turn(Option<(MutexGuard<'static, bool>, usize)>);

impl Turn {
    fn take() -> Turn {
        if SETTLED.load(Ordering::Acquire) {
            return Turn(None);
        }
        let mut looked = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        let (done, unfinished) = compiled();
        let sound = !std::mem::replace(&mut *looked, true) && done > 0 && !unfinished;
        if sound {
            SETTLED.store(true, Ordering::Release);
        }
        let settled = SETTLED.load(Ordering::Acquire);
        Turn((!settled).then_some((looked, done)))
    }

    /// Ends the turn of a page `lines` were read on.
    fn end(self, lines: &[Line]) {
        if let Some((_turn, before)) = self.0
            && !lines.is_empty()
            && compiled().0 == before
        {
            SETTLED.store(true, Ordering::Release);
        }
    }
}

/// Says a model that was compiled is gone, so pages go one by one until none is compiled anew.
pub(crate) fn unsettle() {
    *TURN.lock().unwrap_or_else(PoisonError::into_inner) = true;
}

/// How many of the recognizer's models macOS has compiled for this program, and whether one was
/// begun and not finished.
fn compiled() -> (usize, bool) {
    #[cfg(target_os = "macos")]
    {
        crate::model_cache::compiled_own()
    }
    #[cfg(not(target_os = "macos"))]
    {
        (1, false)
    }
}

/// Whether macOS is compiling a model for this process.
fn compiling() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::model_cache::compiling_own()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The reader's answer, `Err` inside it for a page it could not recognize.
fn ask(
    child: &mut Child,
    width: u32,
    height: u32,
    data: &[u8],
) -> io::Result<Result<Vec<Line>, String>> {
    let (Some(to), Some(from)) = (&mut child.stdin, &mut child.stdout) else {
        return Err(io::ErrorKind::BrokenPipe.into());
    };
    to.write_all(&width.to_le_bytes())?;
    to.write_all(&height.to_le_bytes())?;
    to.write_all(data)?;
    to.flush()?;
    let from = &mut io::BufReader::new(from);
    let mut kind = [0];
    from.read_exact(&mut kind)?;
    match kind[0] {
        LINES => read_lines(from).map(Ok),
        FAILED => read_text(from).map(Err),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn write_lines(to: &mut impl Write, lines: &[Line]) -> io::Result<()> {
    write_u32(to, lines.len())?;
    for line in lines {
        write_text(to, &line.text)?;
        to.write_all(&line.confidence.to_le_bytes())?;
        write_quad(to, &line.quad)?;
        write_u32(to, line.words.len())?;
        for word in &line.words {
            write_text(to, &word.text)?;
            to.write_all(&[u8::from(word.quad.is_some())])?;
            if let Some(quad) = &word.quad {
                write_quad(to, quad)?;
            }
        }
    }
    Ok(())
}

fn read_lines(from: &mut impl Read) -> io::Result<Vec<Line>> {
    (0..read_u32(from)?)
        .map(|_| {
            let text = read_text(from)?;
            let mut confidence = [0; 4];
            from.read_exact(&mut confidence)?;
            let quad = read_quad(from)?;
            let words = (0..read_u32(from)?)
                .map(|_| {
                    let text = read_text(from)?;
                    let mut placed = [0];
                    from.read_exact(&mut placed)?;
                    let quad = match placed[0] {
                        0 => None,
                        _ => Some(read_quad(from)?),
                    };
                    Ok(Word { text, quad })
                })
                .collect::<io::Result<_>>()?;
            Ok(Line {
                text,
                confidence: f32::from_le_bytes(confidence),
                quad,
                words,
            })
        })
        .collect()
}

fn write_quad(to: &mut impl Write, quad: &Quad) -> io::Result<()> {
    for corner in [
        quad.top_left,
        quad.top_right,
        quad.bottom_right,
        quad.bottom_left,
    ] {
        to.write_all(&corner.x.to_le_bytes())?;
        to.write_all(&corner.y.to_le_bytes())?;
    }
    Ok(())
}

fn read_quad(from: &mut impl Read) -> io::Result<Quad> {
    let mut number = || {
        let mut bytes = [0; 8];
        from.read_exact(&mut bytes)?;
        Ok::<_, io::Error>(f64::from_le_bytes(bytes))
    };
    let mut corner = || {
        Ok::<_, io::Error>(Point {
            x: number()?,
            y: number()?,
        })
    };
    Ok(Quad {
        top_left: corner()?,
        top_right: corner()?,
        bottom_right: corner()?,
        bottom_left: corner()?,
    })
}

fn write_text(to: &mut impl Write, text: &str) -> io::Result<()> {
    write_u32(to, text.len())?;
    to.write_all(text.as_bytes())
}

fn read_text(from: &mut impl Read) -> io::Result<String> {
    let mut bytes = vec![0; read_u32(from)? as usize];
    from.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn write_u32(to: &mut impl Write, value: usize) -> io::Result<()> {
    let value = u32::try_from(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    to.write_all(&value.to_le_bytes())
}

fn read_u32(from: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    from.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_cross_the_pipe_whole() {
        let at = |x, y| Point { x, y };
        let quad = Quad {
            top_left: at(1.5, 2.0),
            top_right: at(30.25, 2.5),
            bottom_right: at(30.0, 12.0),
            bottom_left: at(1.0, 11.5),
        };
        let lines = vec![
            Line {
                text: "naïve 図 café".to_owned(),
                confidence: 0.75,
                quad,
                words: vec![
                    Word {
                        text: "naïve".to_owned(),
                        quad: Some(quad),
                    },
                    Word {
                        text: "図".to_owned(),
                        quad: None,
                    },
                ],
            },
            Line {
                text: String::new(),
                confidence: 0.0,
                quad,
                words: Vec::new(),
            },
        ];
        let mut pipe = Vec::new();
        write_lines(&mut pipe, &lines).expect("written");
        assert_eq!(read_lines(&mut pipe.as_slice()).expect("read"), lines);
        pipe.pop();
        assert!(read_lines(&mut pipe.as_slice()).is_err(), "cut short");
    }
}
