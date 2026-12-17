use anyhow::{Result, bail, ensure};

#[derive(Debug)]
pub(crate) enum Change {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}

#[derive(Debug, Default)]
pub(crate) struct Hunk {
    anchor: Option<String>,
    old: Vec<String>,
    new: Vec<String>,
    eof: bool,
    context: Vec<(usize, usize)>,
}

impl Hunk {
    fn empty(&self) -> bool {
        self.old.is_empty() && self.new.is_empty()
    }
}

pub(crate) fn parse(input: &str) -> Result<Vec<Change>> {
    ensure!(input.len() <= 16 * 1024 * 1024, "patch exceeds 16 MiB");
    ensure!(!input.contains('\0'), "NUL in patch");
    let mut lines = input.trim().lines();
    let mut first = lines.next();
    if matches!(first, Some("<<EOF" | "<<'EOF'" | "<<\"EOF\"")) {
        ensure!(
            lines.next_back().is_some_and(|s| s.trim() == "EOF"),
            "missing heredoc EOF"
        );
        first = lines.next();
    }
    ensure!(
        first.map(str::trim) == Some("*** Begin Patch"),
        "expected *** Begin Patch"
    );
    ensure!(
        lines.next_back().map(str::trim) == Some("*** End Patch"),
        "expected *** End Patch"
    );

    let mut changes = Vec::new();
    for (i, line) in lines.enumerate() {
        let n = i + 2;
        ensure!(i < 250_000, "patch exceeds 250000 lines");
        // A leading space in an update always denotes file content, even before ***.
        let header = if matches!(changes.last(), Some(Change::Update { .. })) {
            line.trim_end()
        } else {
            line.trim()
        };
        if let Some(path) = header.strip_prefix("*** Add File: ") {
            changes.push(Change::Add {
                path: path.into(),
                content: String::new(),
            });
        } else if let Some(path) = header.strip_prefix("*** Delete File: ") {
            changes.push(Change::Delete { path: path.into() });
        } else if let Some(path) = header.strip_prefix("*** Update File: ") {
            changes.push(Change::Update {
                path: path.into(),
                move_to: None,
                hunks: vec![],
            });
        } else if header.starts_with("*** Environment ID:") {
            bail!("apply_patch environment selection is unavailable for this turn");
        } else {
            match changes.last_mut() {
                Some(Change::Add { content, .. }) => {
                    let Some(text) = line.strip_prefix('+') else {
                        bail!("line {n}: expected '+' in added file")
                    };
                    content.push_str(text);
                    content.push('\n');
                }
                Some(Change::Update { move_to, hunks, .. }) => {
                    if let Some(dest) = header.strip_prefix("*** Move to: ") {
                        ensure!(
                            hunks.is_empty() && move_to.is_none(),
                            "line {n}: misplaced move"
                        );
                        *move_to = Some(dest.into());
                    } else {
                        parse_line(hunks, line, n)?;
                    }
                }
                _ => bail!("line {n}: expected an Add, Delete or Update File header"),
            }
            continue;
        }
        ensure!(changes.len() <= 4096, "patch exceeds 4096 file changes");
    }
    ensure!(!changes.is_empty(), "empty patch");
    for change in &changes {
        if let Change::Update { hunks, path, .. } = change {
            ensure!(
                hunks.last().is_some_and(|h| !h.empty()),
                "empty update hunk for {path:.240}"
            );
        }
    }
    Ok(changes)
}

fn parse_line(hunks: &mut Vec<Hunk>, line: &str, n: usize) -> Result<()> {
    let marker = line.trim_end();
    if marker == "@@" || marker.starts_with("@@ ") {
        ensure!(
            !hunks.last().is_some_and(Hunk::empty),
            "line {n}: empty update hunk"
        );
        hunks.push(Hunk {
            anchor: marker.strip_prefix("@@ ").map(String::from),
            ..Default::default()
        });
        return Ok(());
    }
    if hunks.is_empty() {
        hunks.push(Hunk::default());
    }
    let last = hunks.len() - 1;
    let h = &mut hunks[last];
    if h.eof {
        ensure!(marker.is_empty(), "line {n}: expected @@ after End of File");
    } else if marker == "*** End of File" {
        ensure!(!h.empty(), "line {n}: End of File without hunk lines");
        h.eof = true;
    } else if let Some(text) = line.strip_prefix('+') {
        h.new.push(text.into());
    } else if let Some(text) = line.strip_prefix('-') {
        h.old.push(text.into());
    } else if line.is_empty() || line.starts_with(' ') {
        let text = line.strip_prefix(' ').unwrap_or(line);
        h.context.push((h.old.len(), h.new.len()));
        h.old.push(text.into());
        h.new.push(text.into());
    } else {
        bail!("line {n}: expected @@, context, '+' or '-'");
    }
    Ok(())
}

fn fold(c: char) -> char {
    match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        _ => c,
    }
}

struct Search<'a> {
    lines: Vec<&'a str>,
    budget: usize,
}

impl Search<'_> {
    fn seek(&mut self, pattern: &[String], start: usize, eof: bool) -> Result<Option<usize>> {
        if pattern.is_empty() {
            return Ok(Some(start));
        }
        let Some(last) = self.lines.len().checked_sub(pattern.len()) else {
            return Ok(None);
        };
        let first = if eof { start.max(last) } else { start };
        // Exhaust exact matches before relaxing comparisons, never the reverse.
        for pass in 0..4 {
            'candidate: for index in first..=last {
                for (&a, b) in self.lines[index..].iter().zip(pattern) {
                    // Charge even empty comparisons. Repeated partial matches and repeated
                    // fuzzy scans across hunks must share one finite work allowance.
                    let cost = 16
                        + if pass == 0 {
                            a.len().min(b.len())
                        } else {
                            a.len() + b.len()
                        };
                    ensure!(self.budget >= cost, "patch match work limit exceeded");
                    self.budget -= cost;
                    let same = match pass {
                        0 => a == b.as_str(),
                        1 => a.trim_end() == b.trim_end(),
                        2 => a.trim() == b.trim(),
                        _ => a.trim().chars().map(fold).eq(b.trim().chars().map(fold)),
                    };
                    if !same {
                        continue 'candidate;
                    }
                }
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    fn required(&mut self, pattern: &[String], start: usize, eof: bool) -> Result<usize> {
        if let Some(pos) = self.seek(pattern, start, eof)? {
            return Ok(pos);
        }
        let expected = pattern
            .iter()
            .take(8)
            .map(|s| format!("{s:.240}"))
            .collect::<Vec<_>>()
            .join("\n");
        if start > 0
            && let Some(pos) = self.seek(pattern, 0, false)?
            && pos < start
        {
            bail!(
                "Matching text at line {} precedes line {}. Put edits in file order and avoid overlapping hunks. Expected:\n{expected}",
                pos + 1,
                start + 1
            );
        }
        bail!(
            "Failed to find expected lines starting at line {}. Use current file text as context. Expected:\n{expected}",
            start + 1
        );
    }
}

pub(crate) fn update(original: &str, hunks: &[Hunk]) -> Result<String> {
    let body = original.strip_prefix('\u{feff}').unwrap_or(original);
    let mut rest = body;
    let mut lines = Vec::new();
    let mut endings = Vec::new();
    while !rest.is_empty() {
        ensure!(
            lines.len() < 1_000_000,
            "patch source exceeds 1000000 lines"
        );
        let (line, tail) = rest.split_at(rest.find(['\r', '\n']).unwrap_or(rest.len()));
        let width = if tail.starts_with("\r\n") {
            2
        } else {
            usize::from(!tail.is_empty())
        };
        lines.push(line);
        endings.push(&tail[..width]);
        rest = &tail[width..];
    }
    let preferred = endings
        .first()
        .copied()
        .filter(|s| !s.is_empty())
        .unwrap_or("\n");
    let mut search = Search {
        lines,
        budget: 128 * 1024 * 1024,
    };
    let mut replacements = Vec::new();
    let mut cursor = 0;
    for h in hunks {
        if let Some(anchor) = &h.anchor {
            cursor = search.required(std::slice::from_ref(anchor), cursor, false)? + 1;
        }
        let mut old = h.old.as_slice();
        let mut new = h.new.as_slice();
        if old.is_empty() {
            replacements.push((search.lines.len(), 0, new));
            continue;
        }
        if old.last().is_some_and(String::is_empty) && search.seek(old, cursor, h.eof)?.is_none() {
            old = &old[..old.len() - 1];
            if new.last().is_some_and(String::is_empty) {
                new = &new[..new.len() - 1];
            }
        }
        let pos = search.required(old, cursor, h.eof)?;
        // Matching may tolerate whitespace. Never write the patch's approximation of a context line.
        let (mut left, mut right) = (0, 0);
        for &(i, j) in &h.context {
            if i >= old.len() || j >= new.len() {
                break;
            }
            if (i, j) != (left, right) {
                replacements.push((pos + left, i - left, &new[right..j]));
            }
            (left, right) = (i + 1, j + 1);
        }
        if (left, right) != (old.len(), new.len()) {
            replacements.push((pos + left, old.len() - left, &new[right..]));
        }
        cursor = pos + old.len();
    }
    replacements.sort_by_key(|r| r.0);
    let mut output = String::from(&original[..original.len() - body.len()]);
    let mut emitted = 0;
    replacements.push((search.lines.len(), 0, &[]));
    for (pos, removed, new) in replacements {
        ensure!(pos >= emitted, "overlapping patch hunks");
        for (line, ending) in search.lines[emitted..pos]
            .iter()
            .zip(&endings[emitted..pos])
        {
            output.push_str(line);
            output.push_str(if ending.is_empty() { preferred } else { ending });
        }
        for line in new {
            output.push_str(line);
            output.push_str(preferred);
        }
        emitted = pos + removed;
    }
    Ok(output)
}
