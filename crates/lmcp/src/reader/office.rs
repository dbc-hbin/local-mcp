//! Read only known text-bearing package parts. Relationships, macros, embedded
//! files and formulas are never followed or evaluated.
use std::io::{Cursor, Read};

use anyhow::{Context, Result, bail, ensure};
use quick_xml::{Reader, events::Event};
use zip::ZipArchive;

use crate::workspace::Workspace;

const XML_LIMIT: usize = 16 * 1024 * 1024;
const EXTRACT_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Document,
    Slide(u32),
    Strings,
    Sheet(u32),
}

fn part(name: &str) -> Option<Part> {
    fn number(name: &str, prefix: &str) -> Option<u32> {
        let digits = name.strip_prefix(prefix)?.strip_suffix(".xml")?;
        digits
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| digits.parse().ok())?
    }
    match name {
        "word/document.xml" => Some(Part::Document),
        "xl/sharedStrings.xml" => Some(Part::Strings),
        _ => number(name, "ppt/slides/slide")
            .map(Part::Slide)
            .or_else(|| number(name, "xl/worksheets/sheet").map(Part::Sheet)),
    }
}

pub(super) fn extract(ws: &Workspace, bytes: &[u8]) -> Result<String> {
    // Cap central-directory records before the ZIP reader builds its index.
    ensure!(
        bytes
            .windows(4)
            .filter(|s| *s == b"PK\x01\x02")
            .take(4097)
            .count()
            <= 4096,
        "too many document entries"
    );
    ws.check()?;
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut parts = archive
        .file_names()
        .filter_map(|name| Some((part(name)?, name.to_owned())))
        .collect::<Vec<_>>();
    parts.sort_unstable();
    ensure!(parts.len() <= 1024, "too many slides or sheets");
    ensure!(
        parts.iter().any(|(kind, _)| *kind != Part::Strings),
        "expected DOCX, PPTX or XLSX"
    );
    let mut remaining = XML_LIMIT;
    let mut compressed = bytes.len() as u64;
    let mut output = String::new();
    let mut strings = Vec::new();
    for (kind, name) in parts {
        ws.check()?;
        let mut file = archive.by_name(&name)?;
        compressed = compressed
            .checked_sub(file.compressed_size())
            .context("overlapping document parts")?;
        ensure!(
            file.size() <= remaining as u64,
            "document XML exceeds 16 MiB"
        );
        let mut xml = Vec::new();
        let mut block = [0; 32768];
        loop {
            ws.check()?;
            let n = file.read(&mut block)?;
            if n == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(n)
                .context("document XML exceeds 16 MiB")?;
            xml.extend_from_slice(&block[..n]);
        }
        ensure!(
            xml.len() as u64 == file.size(),
            "invalid document part size"
        );
        parse(ws, kind, &xml, &mut output, &mut strings)?;
    }
    Ok(output)
}

// Cells may omit blank columns. Keep subsequent values under their original
// headings, but never allocate according to an unchecked cell reference.
fn column(reference: &[u8]) -> Result<usize> {
    let mut index = 0;
    for &c in reference.iter().take_while(|c| c.is_ascii_uppercase()) {
        index = index * 26 + usize::from(c - b'A') + 1;
        ensure!(index <= 16384, "invalid worksheet column");
    }
    ensure!(index != 0, "invalid worksheet column");
    Ok(index)
}

fn parse(
    ws: &Workspace,
    kind: Part,
    xml: &[u8],
    output: &mut String,
    strings: &mut Vec<String>,
) -> Result<()> {
    let mut reader = Reader::from_str(std::str::from_utf8(xml)?);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0;
    let mut root_seen = false;
    let mut capture = false;
    let mut value = String::new();
    let mut shared = false;
    let mut last_column = 0;
    let mut in_cell = false;
    loop {
        ws.check()?;
        match reader.read_event()? {
            Event::Start(e) => {
                if depth == 0 {
                    ensure!(!root_seen, "multiple document roots");
                    root_seen = true;
                }
                depth += 1;
                ensure!(depth <= 128, "document XML is too deeply nested");
                match (kind, e.local_name().as_ref()) {
                    (Part::Sheet(_), b"row") => last_column = 0,
                    (Part::Sheet(_), b"c") => {
                        let current = match e.try_get_attribute("r")? {
                            Some(attr) => column(attr.value.as_ref())?,
                            None => last_column + 1,
                        };
                        ensure!(
                            current > last_column && current <= 16384,
                            "invalid worksheet cell order"
                        );
                        output.extend(std::iter::repeat_n('\t', current - last_column.max(1)));
                        last_column = current;
                        in_cell = true;
                        shared = e
                            .try_get_attribute("t")?
                            .is_some_and(|a| a.value.as_ref() == b"s");
                        value.clear();
                    }
                    (Part::Sheet(_), b"v" | b"t") => capture = in_cell,
                    (Part::Strings, b"si") => value.clear(),
                    (_, b"t") => capture = true,
                    (Part::Document | Part::Slide(_), b"tab") => output.push('\t'),
                    (Part::Document | Part::Slide(_), b"br" | b"cr") => output.push('\n'),
                    _ => {}
                }
            }
            Event::End(e) => {
                depth -= 1;
                match (kind, e.local_name().as_ref()) {
                    (_, b"t" | b"v") => {
                        capture = false;
                        if matches!(kind, Part::Document | Part::Slide(_)) {
                            output.push_str(&value);
                            value.clear();
                        }
                    }
                    (Part::Document | Part::Slide(_), b"p") | (Part::Sheet(_), b"row") => {
                        output.push('\n')
                    }
                    (Part::Strings, b"si") => {
                        ensure!(strings.len() < 100_000, "too many shared strings");
                        strings.push(std::mem::take(&mut value));
                    }
                    (Part::Sheet(_), b"c") => {
                        in_cell = false;
                        let cell = if shared {
                            strings
                                .get(value.trim().parse::<usize>()?)
                                .context("invalid shared string index")?
                        } else {
                            &value
                        };
                        ensure!(
                            output.len() + cell.len() <= EXTRACT_LIMIT,
                            "document text exceeds 4 MiB"
                        );
                        output.push_str(cell);
                    }
                    _ => {}
                }
            }
            Event::Text(text) if capture => value.push_str(&text.decode()?),
            Event::CData(text) if capture => value.push_str(&text.decode()?),
            Event::GeneralRef(entity) if capture => {
                let name = entity.decode()?;
                ensure!(name.len() <= 16, "invalid XML reference");
                value.push_str(&quick_xml::escape::unescape(&format!("&{name};"))?);
            }
            Event::DocType(_) => bail!("document type declarations are not supported"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(
            output.len() <= EXTRACT_LIMIT && value.len() <= EXTRACT_LIMIT,
            "document text exceeds 4 MiB"
        );
    }
    ensure!(root_seen && depth == 0, "incomplete document XML");
    Ok(())
}
