//! In-memory conversion adapted from can1357/oh-my-pi, crates/natives/src/pdf.rs
//! (5d4b1ddf1fbf444826eb6695e5c97cbcbed4f18c, MIT). Use pdf-inspector's
//! plaintext layout path instead of Markdown so line selectors retain meaning.
use std::{
    env,
    io::{self, Read, Write},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use lopdf::{Document, LoadOptions};
use pdf_inspector::{
    extract_text_with_positions_mem,
    extractor::{ItemType, group_into_lines_preserving_all_text},
};

use super::INPUT_LIMIT;
use crate::workspace::Workspace;

const WORKER: &str = "--lmcp-pdf-worker";
const TEXT_LIMIT: usize = 4 * 1024 * 1024;
const PAGE_LIMIT: usize = 512;
const TOO_LARGE: u8 = 2;
const NO_TEXT: u8 = 3;
const FAILURE: &str =
    "PDF extraction failed: invalid, restricted or over limit (512 pages, 6 seconds)";

/// Handle only the private invocation, before normal CLI or data-directory setup.
pub(crate) fn worker() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    if args.next()? != WORKER || args.next().is_some() {
        return None;
    }
    Some(convert_pdf().unwrap_or(ExitCode::FAILURE))
}

fn convert_pdf() -> Result<ExitCode> {
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(INPUT_LIMIT as u64 + 1)
        .read_to_end(&mut input)?;
    ensure!(input.len() <= INPUT_LIMIT, FAILURE);

    // pdf-inspector retries owner-protected files with the empty password.
    // Reject even auto-decrypted PDFs before extracting any content.
    let document = Document::load_mem_with_options(
        &input,
        LoadOptions {
            max_decompressed_size: Some(INPUT_LIMIT),
            ..Default::default()
        },
    )?;
    ensure!(
        !document.trailer.has(b"Encrypt") && !document.was_encrypted(),
        FAILURE
    );
    let count = document.page_iter().take(PAGE_LIMIT + 1).count();
    ensure!((1..=PAGE_LIMIT).contains(&count), FAILURE);
    drop(document);

    let mut items = extract_text_with_positions_mem(&input)?;
    items.retain(|item| matches!(item.item_type, ItemType::Text));
    let mut lines = group_into_lines_preserving_all_text(items)
        .into_iter()
        .peekable();
    let mut text = String::new();
    for page in 1..=count {
        let start = text.len();
        while let Some(line) = lines.next_if(|line| line.page as usize == page) {
            text.push_str(&line.text());
            if !text.ends_with('\n') {
                text.push('\n');
            }
            if text.len() > TEXT_LIMIT {
                return Ok(TOO_LARGE.into());
            }
        }
        // A blank page still occupies a line in the previous PDFKit contract.
        if text.len() == start {
            text.push('\n');
        }
    }
    ensure!(lines.next().is_none(), FAILURE);
    if text.len() > TEXT_LIMIT {
        return Ok(TOO_LARGE.into());
    }
    if text.trim().is_empty() {
        return Ok(NO_TEXT.into());
    }
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

pub(super) fn extract(ws: &Workspace, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new(env::current_exe()?)
        .arg(WORKER)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    thread::scope(|scope| {
        // Supervise both pipe I/O and parsing; a blocked write must not stall cancellation.
        let transfer = scope.spawn(move || -> io::Result<_> {
            input.write_all(bytes)?;
            drop(input);
            let mut text = Vec::new();
            output.take(TEXT_LIMIT as u64 + 1).read_to_end(&mut text)?;
            Ok(text)
        });
        let result = (|| -> Result<_> {
            loop {
                ws.check()?;
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                ensure!(Instant::now() < deadline, FAILURE);
                thread::sleep(Duration::from_millis(10));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            child.wait()?;
        }
        let status = result?;
        let text = transfer.join().map_err(|_| anyhow::anyhow!(FAILURE))??;
        match status.code() {
            Some(0) if text.len() <= TEXT_LIMIT => Ok(text),
            Some(code) if code == i32::from(TOO_LARGE) => bail!("PDF text exceeds 4 MiB"),
            Some(code) if code == i32::from(NO_TEXT) => bail!("PDF has no extractable text"),
            _ => bail!(FAILURE),
        }
    })
}
