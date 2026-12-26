use anyhow::{Context, Result, ensure};
use regex::bytes::{Regex, RegexBuilder};

use super::Job;

const LINE_LIMIT: usize = 4096;
const MATCH_LIMIT: usize = 8;

pub(super) struct Watch {
    pattern: Regex,
    line: Vec<u8>,
    skip: bool,
    remaining: usize,
}

impl Watch {
    pub(super) fn new(pattern: String) -> Result<Self> {
        ensure!(
            (1..=4096).contains(&pattern.len()),
            "notify must be 1..4096 bytes"
        );
        let pattern = RegexBuilder::new(&pattern)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .context("invalid notify regex")?;
        Ok(Self {
            pattern,
            line: Vec::new(),
            skip: false,
            remaining: MATCH_LIMIT,
        })
    }

    pub(super) async fn observe(
        mut self,
        job: &Job,
        bytes: &[u8],
        background: bool,
    ) -> Option<Self> {
        if !background {
            // Never treat a foreground line's suffix as a fresh anchored match.
            self.skip = !bytes.ends_with(b"\n");
            return Some(self);
        }
        let bytes = bytes.to_vec();
        // As for ready.log, keep user regex work off the async executor and
        // outside the job lock. Only one bounded chunk is in flight per job.
        let (watch, matches) = match tokio::task::spawn_blocking(move || {
            let matches = self.scan(&bytes);
            (self, matches)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                eprintln!("lmcp: job {} notify disabled: {error}", job.id);
                return None;
            }
        };
        for line in matches {
            job.notify_line(line);
        }
        (watch.remaining != 0).then_some(watch)
    }

    fn scan(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut matches = Vec::new();
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let content = part.strip_suffix(b"\n").unwrap_or(part);
            self.skip |= self.line.len() + content.len() > LINE_LIMIT;
            if !self.skip {
                self.line.extend_from_slice(content);
            }
            if part.ends_with(b"\n") {
                self.finish_line(&mut matches);
                if self.remaining == 0 {
                    break;
                }
            }
        }
        if bytes.is_empty() && !self.line.is_empty() {
            self.finish_line(&mut matches);
        }
        matches
    }

    fn finish_line(&mut self, matches: &mut Vec<String>) {
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        if !self.skip && self.pattern.is_match(line) {
            matches.push(String::from_utf8_lossy(line).into_owned());
            self.remaining -= 1;
        }
        self.line.clear();
        self.skip = false;
    }
}
