use std::{
    collections::VecDeque,
    io::{Cursor, ErrorKind, Read},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use cap_std::fs::{Dir, OpenOptions};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, Limits,
    codecs::{gif::GifDecoder, jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::workspace::Workspace;

mod office;
#[cfg(target_os = "macos")]
pub(crate) mod pdf;

const INPUT_LIMIT: usize = 8 * 1024 * 1024;
const TEXT_LIMIT: usize = 512 * 1024;
const TEXT_ERROR: &str = "read exceeds 512 KiB; select fewer lines with :start-end";
const IMAGE_LIMIT: usize = 8 * 1024 * 1024;
const PIXEL_LIMIT: u64 = 16 * 1024 * 1024;
const DECODE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    #[serde(default)]
    outline: bool,
    #[serde(default)]
    hash: bool,
}

pub(crate) enum Lines {
    All,
    Tail(usize),
    Ranges(VecDeque<(usize, usize)>),
}

fn positive(s: &str) -> Result<usize> {
    ensure!(
        s.bytes().all(|b| b.is_ascii_digit()),
        "invalid line selector"
    );
    s.parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .context("line numbers and counts must be positive integers")
}

pub(crate) fn parse_lines(s: &str) -> Result<Lines> {
    if let Some(count) = s.strip_prefix('-') {
        return Ok(Lines::Tail(positive(count)?));
    }
    let mut ranges = Vec::new();
    for part in s.split(',') {
        ensure!(ranges.len() < 256, "read supports at most 256 line ranges");
        let (start, end) = if let Some((start, end)) = part.split_once('-') {
            (
                positive(start)?,
                if end.is_empty() {
                    usize::MAX
                } else {
                    positive(end)?
                },
            )
        } else if let Some((start, count)) = part.split_once('+') {
            let start = positive(start)?;
            (
                start,
                start
                    .checked_add(positive(count)? - 1)
                    .context("line range overflow")?,
            )
        } else {
            let line = positive(part)?;
            (line, line)
        };
        ensure!(start <= end, "line range ends before it starts");
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    Ok(Lines::Ranges(ranges.into()))
}

pub(crate) fn read(ws: &Workspace, args: Value) -> Result<Value> {
    let Args {
        path,
        outline,
        hash,
    } = serde_json::from_value(args)?;
    ensure!(!path.is_empty(), "read requires a nonempty path");
    let mut name = path.as_str();
    let mut raw = false;
    let mut lines = Lines::All;
    loop {
        ws.check()?;
        let (root, relative) = ws.resolve(name)?;
        let metadata = match root.symlink_metadata(&relative) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Try each literal spelling before peeling another selector.
                let Some((base, suffix)) = name.rsplit_once(':') else {
                    return Err(e.into());
                };
                if suffix == "raw" && !raw {
                    raw = true;
                } else if matches!(lines, Lines::All)
                    && matches!(suffix.as_bytes().first(), Some(b'0'..=b'9' | b'-'))
                {
                    lines = parse_lines(suffix)?;
                } else {
                    return Err(e.into());
                }
                name = base;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if metadata.is_dir() {
            ensure!(!outline && !hash, "outline and hash require a file");
            ensure!(
                matches!(lines, Lines::All),
                "line selectors require a text file"
            );
            return list(ws, root.open_dir(relative)?);
        }
        ensure!(
            metadata.is_file(),
            "read requires a regular file or directory"
        );
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            use rustix::fs::OFlags;
            // A concurrent replacement with a FIFO must not block the worker.
            options.custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32);
        }
        let file = root.open_with(relative, &options)?;
        ensure!(file.metadata()?.is_file(), "read requires a regular file");
        ensure!(
            !outline || (!raw && matches!(lines, Lines::All)),
            "outline cannot be combined with :raw or line selectors"
        );
        let mut file = file.take((INPUT_LIMIT + 1) as u64);
        let mut bytes = Vec::new();
        (&mut file).take(65536).read_to_end(&mut bytes)?;
        let image = matches!(
            image::guess_format(&bytes),
            Ok(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif)
        );
        let pdf = !raw && bytes.starts_with(b"%PDF-");
        let office = !raw && bytes.starts_with(b"PK\x03\x04");
        if !image && !pdf && !office && !outline && !hash {
            return text(ws, Cursor::new(bytes).chain(file.into_inner()), lines);
        }
        file.read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= INPUT_LIMIT,
            "image, document, outline or hash input exceeds 8 MiB"
        );
        ws.check()?;
        ensure!(
            !outline || !(image || pdf || office),
            "outline requires UTF-8 source"
        );
        let content = if image {
            ensure!(
                matches!(lines, Lines::All),
                "line selectors require a text file"
            );
            let mime = validate_image(&bytes)?;
            json!({"image_url": format!("data:{mime};base64,{}", STANDARD.encode(&bytes))})
        } else if pdf {
            #[cfg(target_os = "macos")]
            {
                text(ws, pdf::extract(ws, &bytes)?.as_slice(), lines)?
            }
            #[cfg(not(target_os = "macos"))]
            bail!("PDF extraction requires macOS")
        } else if office {
            text(ws, office::extract(ws, &bytes)?.as_bytes(), lines)?
        } else if outline {
            source_outline(ws, &bytes)?
        } else {
            text(ws, bytes.as_slice(), lines)?
        };
        ws.check()?;
        return Ok(if hash {
            json!({"hash":format!("blake3:{}", blake3::hash(&bytes)), "content": content})
        } else {
            content
        });
    }
}

fn list(ws: &Workspace, dir: Dir) -> Result<Value> {
    ensure!(
        !ws.is_private(&dir.dir_metadata()?),
        "daemon data is private"
    );
    let mut entries = Vec::new();
    let mut bytes = 0;
    for entry in dir.entries()? {
        ws.check()?;
        let entry = entry?;
        let mut name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("directory contains a non-UTF-8 name"))?;
        if entry.file_type()?.is_dir() {
            if ws.is_private(&entry.metadata()?) {
                continue;
            }
            name.push('/');
        }
        bytes += name.len() + usize::from(!entries.is_empty());
        ensure!(
            bytes <= TEXT_LIMIT,
            "directory listing exceeds 512 KiB; use glob to narrow it"
        );
        entries.push(name);
    }
    entries.sort_unstable();
    Ok(Value::String(entries.join("\n")))
}

fn source_outline(ws: &Workspace, bytes: &[u8]) -> Result<Value> {
    use std::sync::LazyLock;
    static DECL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"^(?:(?:pub(?:\([^)]*\))?|export|default|public|private|protected|static|abstract|async|unsafe|final|open|declare)\s+)*(?:(?:fn|struct|enum|trait|impl|mod|type|class|def|interface|function|func|protocol|namespace|const|record|actor)\b|#{1,6}\s)"
    ).unwrap()
    });
    ensure!(!bytes.contains(&0), "outline requires UTF-8 source");
    let mut declarations = Vec::new();
    let mut size = 0;
    for (i, line) in std::str::from_utf8(bytes)?.lines().enumerate() {
        if i % 256 == 0 {
            ws.check()?;
        }
        let line = line.trim();
        if DECL.is_match(line) {
            size += line.len();
            ensure!(
                size <= TEXT_LIMIT && declarations.len() < 4096,
                "outline too large; read a line range instead"
            );
            declarations.push(json!({"line":i+1,"text":line}));
        }
    }
    Ok(json!({"kind":"outline", "declarations":declarations}))
}

fn text(ws: &Workspace, mut file: impl Read, mut lines: Lines) -> Result<Value> {
    const BLOCK: usize = 64 * 1024;
    let mut buf = Vec::with_capacity(BLOCK);
    let mut output = String::new();
    let mut tail = VecDeque::<u8>::new();
    let mut line = 1;
    loop {
        ws.check()?;
        let room = BLOCK - buf.len();
        let n = (&mut file).take(room as u64).read_to_end(&mut buf)?;
        ensure!(!buf.contains(&0), "cannot read binary data as text");
        let chunk = match std::str::from_utf8(&buf) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() && n == room => {
                std::str::from_utf8(&buf[..e.valid_up_to()])?
            }
            Err(_) => bail!("cannot read binary or invalid UTF-8 data as text"),
        };
        match &mut lines {
            Lines::Tail(_) => {
                // Keep one extra byte to distinguish a complete tail from a cut first line.
                tail.extend(chunk.as_bytes());
                tail.drain(..tail.len().saturating_sub(TEXT_LIMIT + 1));
            }
            Lines::All => {
                ensure!(output.len() + chunk.len() <= TEXT_LIMIT, TEXT_ERROR);
                output.push_str(chunk);
            }
            Lines::Ranges(ranges) => {
                for part in chunk.split_inclusive('\n') {
                    while ranges.front().is_some_and(|&(_, end)| end < line) {
                        ranges.pop_front();
                    }
                    if ranges.front().is_some_and(|&(start, _)| start <= line) {
                        ensure!(output.len() + part.len() <= TEXT_LIMIT, TEXT_ERROR);
                        output.push_str(part);
                    }
                    line += usize::from(part.ends_with('\n'));
                    if ranges.is_empty() {
                        break;
                    }
                }
            }
        }
        if n < room {
            break;
        }
        let consumed = chunk.len();
        buf.drain(..consumed);
    }
    if let Lines::Tail(count) = lines {
        let bytes = tail.make_contiguous();
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let start = body
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, b)| **b == b'\n')
            .nth(count - 1)
            .map_or(0, |(i, _)| i + 1);
        ensure!(bytes.len() - start <= TEXT_LIMIT, TEXT_ERROR);
        output.push_str(std::str::from_utf8(&bytes[start..])?);
    }
    Ok(Value::String(output))
}

fn check_decoder(decoder: &mut impl ImageDecoder, limits: Limits) -> Result<()> {
    let (w, h) = decoder.dimensions();
    ensure!(
        u64::from(w) * u64::from(h) <= PIXEL_LIMIT && decoder.total_bytes() <= DECODE_LIMIT,
        "image exceeds decoded pixel or memory limit"
    );
    decoder.set_limits(limits)?;
    Ok(())
}

fn frames<'a>(decoder: impl AnimationDecoder<'a>) -> Result<()> {
    let mut pixels = 0;
    for (index, frame) in decoder.into_frames().enumerate() {
        ensure!(index < 1024, "animation exceeds 1024 frames");
        let frame = frame?;
        let (w, h) = frame.buffer().dimensions();
        pixels += u64::from(w) * u64::from(h);
        ensure!(
            pixels <= PIXEL_LIMIT,
            "animation exceeds decoded pixel limit"
        );
    }
    ensure!(pixels != 0, "image has no frames");
    Ok(())
}

pub(crate) fn validate_image(bytes: &[u8]) -> Result<&'static str> {
    ensure!(bytes.len() <= IMAGE_LIMIT, "image exceeds 8 MiB");
    let mut limits = Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(DECODE_LIMIT);
    let input = Cursor::new(bytes);
    match image::guess_format(bytes)? {
        ImageFormat::Png => {
            ensure!(
                bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82"),
                "missing PNG end chunk"
            );
            let mut decoder = PngDecoder::with_limits(input, limits.clone())?;
            check_decoder(&mut decoder, limits)?;
            if decoder.is_apng()? {
                frames(decoder.apng()?)?;
            } else {
                DynamicImage::from_decoder(decoder)?;
            }
            Ok("image/png")
        }
        ImageFormat::Jpeg => {
            ensure!(
                bytes.windows(2).any(|b| b == [0xff, 0xd9]),
                "missing JPEG end marker"
            );
            let mut decoder = JpegDecoder::new(input)?;
            check_decoder(&mut decoder, limits)?;
            DynamicImage::from_decoder(decoder)?;
            Ok("image/jpeg")
        }
        ImageFormat::Gif => {
            ensure!(bytes.ends_with(b";"), "missing GIF trailer");
            let mut decoder = GifDecoder::new(input)?;
            check_decoder(&mut decoder, limits)?;
            frames(decoder)?;
            Ok("image/gif")
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(input)?;
            check_decoder(&mut decoder, limits)?;
            if decoder.has_animation() {
                frames(decoder)?;
            } else {
                DynamicImage::from_decoder(decoder)?;
            }
            Ok("image/webp")
        }
        _ => bail!("expected PNG, JPEG, GIF, or WebP"),
    }
}
