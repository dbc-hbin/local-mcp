use std::{cmp::Reverse, collections::BinaryHeap};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::LIMIT;
use crate::workspace::Workspace;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Replacement {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Edit {
    Multiple {
        path: String,
        edits: Vec<Replacement>,
    },
    Single {
        path: String,
        #[serde(rename = "oldText")]
        old: String,
        #[serde(rename = "newText")]
        new: String,
        #[serde(default, rename = "replaceAll")]
        all: bool,
    },
}

impl Edit {
    pub(super) fn parts(self) -> (String, Vec<Replacement>) {
        match self {
            Self::Multiple { path, edits } => (path, edits),
            Self::Single {
                path,
                old,
                new,
                all,
            } => (
                path,
                vec![Replacement {
                    old_text: old,
                    new_text: new,
                    replace_all: all,
                }],
            ),
        }
    }
}

const BOM: char = '\u{feff}';

pub(super) fn body(text: &str) -> &str {
    text.strip_prefix(BOM).unwrap_or(text)
}

pub(super) fn lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn ending(text: &str) -> Option<&'static str> {
    let tail = &text[text.find(['\r', '\n'])?..];
    Some(if tail.starts_with("\r\n") {
        "\r\n"
    } else if tail.starts_with('\r') {
        "\r"
    } else {
        "\n"
    })
}

fn styled(text: &str, style: Option<&str>) -> String {
    match style {
        None => text.to_owned(),
        Some("\n") => lf(text),
        Some(eol) => lf(text).replace('\n', eol),
    }
}

fn terminated_lines(mut text: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let (line, tail) = text.split_at(text.find(['\r', '\n'])?);
        let (ending, rest) = tail.split_at(if tail.starts_with("\r\n") { 2 } else { 1 });
        text = rest;
        Some((line, ending))
    })
}

pub(super) fn overwrite(ws: &Workspace, original: Option<&str>, content: String) -> Result<String> {
    let Some(old) = original else {
        return Ok(content);
    };
    let Some(preferred) = ending(old) else {
        return Ok(if old.starts_with(BOM) && !content.starts_with(BOM) {
            format!("{BOM}{content}")
        } else {
            content
        });
    };
    let mut source = terminated_lines(body(old)).peekable();
    let mut current = source.next();
    let mut result = String::new();
    if old.starts_with(BOM) || content.starts_with(BOM) {
        result.push(BOM);
    }
    let content = lf(body(&content));
    let mut lines = content.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        ws.check()?;
        let Some(text) = line.strip_suffix('\n') else {
            result.push_str(line);
            break;
        };
        let mut eol = preferred;
        if let Some((old_line, original_ending)) = current {
            // An insertion just before an unchanged line must not steal its ending.
            if old_line != text && source.peek().is_some_and(|(next, _)| *next == text) {
                if let Some((_, matched)) = source.next() {
                    eol = matched;
                }
                current = source.next();
            } else if old_line == text
                || lines.peek().and_then(|next| next.strip_suffix('\n')) != Some(old_line)
            {
                eol = original_ending;
                current = source.next();
            }
        }
        result.push_str(text);
        result.push_str(eol);
    }
    Ok(result)
}

// Keep only the next match per edit, including for a one-byte replaceAll on a large file.
pub(super) fn replace(
    ws: &Workspace,
    original: &str,
    mut edits: Vec<Replacement>,
) -> Result<String> {
    ensure!(!edits.is_empty(), "edits must not be empty");
    let source = body(original);
    let style = ending(source);
    let mut matches = BinaryHeap::new();
    for (i, edit) in edits.iter_mut().enumerate() {
        ws.check()?;
        ensure!(!edit.old_text.is_empty(), "oldText must not be empty");
        let start = source
            .find(&edit.old_text)
            .with_context(|| format!("edit {}: oldText did not match", i + 1))?;
        edit.new_text = styled(&edit.new_text, style);
        matches.push(Reverse((start, i)));
    }
    let mut output = String::from(&original[..original.len() - source.len()]);
    let mut cursor = 0;
    while let Some(Reverse((start, i))) = matches.pop() {
        ws.check()?;
        let edit = &edits[i];
        ensure!(start >= cursor, "overlapping edits at byte {start}");
        ensure!(
            output.len() + start - cursor + edit.new_text.len() <= LIMIT,
            "edit exceeds 64 MiB"
        );
        output.push_str(&source[cursor..start]);
        output.push_str(&edit.new_text);
        cursor = start + edit.old_text.len();
        // Advance one scalar, not one match: 'aa' in 'aaa' is ambiguous even with replaceAll.
        let next = start
            + edit
                .old_text
                .chars()
                .next()
                .context("empty oldText")?
                .len_utf8();
        if let Some(offset) = source[next..].find(&edit.old_text) {
            ensure!(
                edit.replace_all,
                "edit {}: oldText matches multiple locations",
                i + 1
            );
            matches.push(Reverse((next + offset, i)));
        }
    }
    ensure!(
        output.len() + source.len() - cursor <= LIMIT,
        "edit exceeds 64 MiB"
    );
    output.push_str(&source[cursor..]);
    Ok(output)
}
