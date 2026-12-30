//! Share one authorized read across all queries with the same root.
use super::{
    render::Section,
    walk::{Budget, Visitor},
};
use crate::builtin::filesystem::{
    access::{Access, Fault, Node, Result},
    limits::MAX_FILE_BYTES,
    pattern,
};
use std::path::{Path, PathBuf};
use vela_protocol::contracts::filesystem::{FileStamp, SearchOptions, SearchOutput};

pub(super) struct Hits {
    pub path: PathBuf,
    pub version: FileStamp,
    pub lines: Vec<[usize; 2]>,
}
pub(super) struct Query<'a> {
    pub index: usize,
    pub hits: Vec<Hits>,
    root: &'a str,
    options: &'a SearchOptions,
    glob: Option<globset::GlobMatcher>,
    text_pattern: Option<regex::Regex>,
    shown: usize,
    total: usize,
    clipped: bool,
    incomplete: bool,
    exhausted: bool,
}
pub(super) struct Scan<'a> {
    pub queries: Vec<Query<'a>>,
    pub output: &'a mut [Section],
}

impl<'a> Query<'a> {
    pub fn new(index: usize, options: &'a SearchOptions, root: &'a str) -> Result<Self> {
        Ok(Self {
            index,
            hits: Vec::new(),
            options,
            glob: pattern::parse_glob(options)
                .map_err(|_| Fault::Unavailable)?
                .map(|glob| glob.compile_matcher()),
            text_pattern: pattern::compile_text(options).map_err(|_| Fault::Unavailable)?,
            root,
            shown: 0,
            total: 0,
            clipped: false,
            incomplete: false,
            exhausted: false,
        })
    }
    // Count continues past the display cap. Other queries stop after the first omitted hit.
    fn finished(&self) -> bool {
        self.options.output != SearchOutput::Count
            && (self.exhausted || (self.clipped && self.shown >= self.options.max_matches))
    }
    fn accepts(&self, name: &str) -> bool {
        let path = Path::new(name);
        self.glob.as_ref().is_none_or(|glob| {
            glob.is_match(path)
                || path.file_name().is_some_and(|base| glob.is_match(base))
                || path.strip_prefix(self.root).is_ok_and(|p| glob.is_match(p))
        })
    }
    pub fn finish(&self, out: &mut Section, result: Result<()>) -> Result<()> {
        let result = result.and(if self.incomplete || self.exhausted {
            Err(Fault::Limit)
        } else {
            Ok(())
        });
        if self.options.output == SearchOutput::Count && result.is_ok() {
            out.total(self.total);
        }
        out.truncated |= self.clipped;
        out.finish(result)
    }

    fn listing(&mut self, name: &str, out: &mut Section, budget: &mut Budget) {
        if self.shown == self.options.max_matches {
            self.clipped = true;
            return;
        }
        if budget.hits == 0 {
            self.exhausted = true;
            return;
        }
        budget.hits -= 1;
        out.files += 1;
        self.shown += 1;
        out.line("", name);
    }

    fn search(
        &mut self,
        file: &Document<'_>,
        out: &mut Section,
        budget: &mut Budget,
    ) -> Result<()> {
        let Some(pattern) = &self.text_pattern else {
            self.listing(file.name, out, budget);
            return Ok(());
        };
        let o = self.options;
        let mut lines = Vec::new();
        let mut count = 0;
        let mut record = |span| -> Result<()> {
            count += 1;
            let used = if o.output == SearchOutput::Matches {
                lines.len()
            } else {
                0
            };
            if self.shown + used >= o.max_matches {
                self.clipped = true;
            } else if o.output == SearchOutput::Matches || lines.is_empty() {
                if budget.hits == 0 {
                    if o.output == SearchOutput::Count {
                        self.clipped = true;
                    } else {
                        self.exhausted = true;
                    }
                    return Ok(());
                }
                budget.hits -= 1;
                lines.push(span);
            } else if lines.len() < 256 {
                lines.push(span);
            } else {
                self.clipped = true;
            }
            Ok(())
        };
        if o.multiline {
            multiline(file, pattern, &mut record)?;
        } else {
            for (i, line) in file.text.lines().enumerate() {
                if i % 256 == 0 {
                    file.fs.check()?;
                }
                if pattern.is_match(line) {
                    record([i + 1, i + 1])?;
                }
            }
        }
        self.total += count;
        out.hits = self.total;
        out.files += usize::from(count > 0);
        if lines.is_empty() {
            return Ok(());
        }
        if o.output == SearchOutput::Matches {
            write_match_header(file, out);
        }
        self.shown += match o.output {
            SearchOutput::Files => {
                out.line("", file.name);
                1
            }
            SearchOutput::Count => {
                out.line(file.name, &format!(": {count}"));
                1
            }
            SearchOutput::Matches => {
                print_lines(file, &lines, o, out)?;
                lines.len()
            }
        };
        self.hits.push(Hits {
            path: file.node.path.clone(),
            version: file.node.stamp,
            lines,
        });
        Ok(())
    }
}

struct Document<'a> {
    fs: &'a Access<'a>,
    node: &'a Node,
    name: &'a str,
    text: &'a str,
}

fn multiline(
    file: &Document<'_>,
    pattern: &regex::Regex,
    record: &mut impl FnMut([usize; 2]) -> Result<()>,
) -> Result<()> {
    let mut pos = 0;
    let mut line = 1;
    let mut previous = 0;
    for hit in pattern.find_iter(file.text) {
        file.fs.check()?;
        line += memchr::memchr_iter(b'\n', &file.text.as_bytes()[pos..hit.start()]).count();
        let first = line;
        line += memchr::memchr_iter(b'\n', hit.as_str().as_bytes()).count();
        pos = hit.end();
        let last = line - usize::from(hit.as_str().ends_with('\n'));
        if last > previous && hit.start() < file.text.len() {
            record([first.max(previous + 1), last])?;
            previous = last;
        }
    }
    Ok(())
}

fn write_match_header(file: &Document<'_>, out: &mut Section) {
    if file.fs.editable() {
        out.line(
            &format!("[version={}] ", file.fs.version(file.node, file.text)),
            file.name,
        );
    } else {
        out.line("", file.name);
    }
}

fn print_lines(
    file: &Document<'_>,
    lines: &[[usize; 2]],
    options: &SearchOptions,
    out: &mut Section,
) -> Result<()> {
    let mut spans = lines.iter().peekable();
    for (i, line) in file.text.lines().enumerate() {
        if i % 256 == 0 {
            file.fs.check()?;
        }
        let n = i + 1;
        while spans
            .peek()
            .is_some_and(|s| s[1] + options.context_after < n)
        {
            spans.next();
        }
        let Some(span) = spans.peek() else { break };
        if span[0] <= n + options.context_before {
            out.line(&format!("{n}: "), line);
        }
        if out.truncated {
            break;
        }
    }
    Ok(())
}

impl Visitor for Scan<'_> {
    fn include_ignored(&self) -> bool {
        self.queries
            .first()
            .is_some_and(|q| q.options.include_ignored)
    }
    fn finished(&self) -> bool {
        self.queries.iter().all(Query::finished)
    }
    fn visit(&mut self, fs: &Access<'_>, node: &Node, budget: &mut Budget) -> Result<()> {
        if node.meta.is_dir() {
            return Ok(());
        }
        let name = fs.relative(&node.path)?;
        let mut text = None;
        for q in &mut self.queries {
            if q.finished() || !q.accepts(&name) {
                continue;
            }
            if q.text_pattern.is_some() && node.meta.len() > MAX_FILE_BYTES as u64 {
                q.incomplete = true;
                continue;
            }
            if q.text_pattern.is_some() && text.is_none() {
                text = Some(match fs.text(node, &mut budget.bytes, MAX_FILE_BYTES) {
                    Err(Fault::Binary) => None,
                    other => Some(other?),
                });
            }
            if q.text_pattern.is_some() && matches!(text, Some(None)) {
                continue;
            }
            let file = Document {
                fs,
                node,
                name: &name,
                text: text.as_ref().and_then(Option::as_deref).unwrap_or_default(),
            };
            q.search(&file, &mut self.output[q.index], budget)?;
        }
        Ok(())
    }
}
